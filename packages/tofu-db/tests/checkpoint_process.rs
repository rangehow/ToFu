//! Kill a private embedded writer mid-checkpoint. Process death leaves the OS
//! page cache alive. The deterministic VFS tests cover power loss separately.

use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Once, OnceLock};
use tofu_db::control::ControlFile;
use tofu_db::entity::{EntityDatabase, EntityKey};
use tofu_db::vfs::{
    BoundedDirectoryEntries, BoundedDirectoryMatches, FileKind, OpenRequest, RealVfs, Vfs, VfsFile,
};
use tofu_db::wal::WalDurability;

const CHILD_STAGE: &str = "TOFUDB_TEST_CHECKPOINT_CHILD_STAGE";
const RENAMED: &str = "renamed-block";
const SUCCESSOR: &str = "before-successor-directory-sync";
const RETIRING: &str = "before-wal-unlink";
const UNLINKED: &str = "after-wal-unlink";

struct CheckpointVfs {
    stage: String,
    armed: OnceLock<(PathBuf, u64)>,
    successor: OnceLock<PathBuf>,
    reached: Once,
}

impl CheckpointVfs {
    fn pause(&self, stage: &str) {
        if self.stage == stage {
            if let Some((_, acknowledged)) = self.armed.get() {
                // Concurrent shard publishers must all stay behind this point.
                self.reached.call_once(|| {
                    println!("\n{stage} {acknowledged}");
                    io::stdout().flush().unwrap();
                    // The parent holds the pipe open until it kills this child.
                    // EOF also releases us if the parent itself disappears.
                    let _ = io::stdin().read_exact(&mut [0]);
                    panic!("checkpoint child was released instead of killed");
                });
            }
        }
    }
}

impl Vfs for CheckpointVfs {
    fn supports_concurrent_file_publication(&self) -> bool {
        // Serialize only the successor cut so another publisher cannot
        // race to the same directory while the empty WAL is being synced.
        self.stage != SUCCESSOR && RealVfs.supports_concurrent_file_publication()
    }

    fn supports_buffered_wal_writes(&self) -> bool {
        RealVfs.supports_buffered_wal_writes()
    }

    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let file = RealVfs.open(path, request)?;
        if self.armed.get().is_some()
            && request.create_new
            && path.extension().is_some_and(|ext| ext == "wal")
        {
            self.successor.set(path.to_owned()).unwrap();
        }
        Ok(file)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        RealVfs.create_dir(path)
    }

    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        RealVfs.rename(source, destination)?;
        if destination.extension().is_some_and(|ext| ext == "blk") {
            self.pause(RENAMED);
        }
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        if self.armed.get().is_some_and(|(wal, _)| wal == path) {
            self.pause(RETIRING);
            RealVfs.remove_file(path)?;
            self.pause(UNLINKED);
            return Ok(());
        }
        RealVfs.remove_file(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        RealVfs.metadata(path)
    }

    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        RealVfs.read_directory(path)
    }

    fn read_directory_bounded(
        &self,
        path: &Path,
        max: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        RealVfs.read_directory_bounded(path, max)
    }

    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        prefix: &str,
        scanned: usize,
        matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        RealVfs.match_directory_prefix_bounded(path, prefix, scanned, matches)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        if self.successor.get().and_then(|wal| wal.parent()) == Some(path) {
            self.pause(SUCCESSOR);
        }
        RealVfs.sync_directory(path)
    }
}

fn key(i: u8) -> EntityKey {
    EntityKey::new(4, 7, "items", &[i]).unwrap()
}

fn checkpoint_child(stage: String) -> io::Result<()> {
    let vfs = Arc::new(CheckpointVfs {
        stage,
        armed: OnceLock::new(),
        successor: OnceLock::new(),
        reached: Once::new(),
    });
    let mut db = EntityDatabase::open_with_vfs(&std::env::current_dir()?, vfs.clone())?;
    assert_eq!(
        db.writer_engine_mut()?.wal_durability(),
        WalDurability::Strict
    );
    let mut tx = db.begin(4, 7)?;
    db.put(&mut tx, key(1), b"updated".to_vec())?;
    db.delete(&mut tx, key(2))?;
    db.put(&mut tx, key(3), b"inserted".to_vec())?;
    let acknowledged = db.commit(tx)?;
    db.merge_overlay_fully()?;
    vfs.armed
        .set((db.writer_engine_mut()?.wal_path()?, acknowledged))
        .unwrap();
    db.checkpoint()?;
    panic!("checkpoint missed the requested publication boundary");
}

struct Writer(Child);

impl Drop for Writer {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

#[test]
fn second_checkpoint_survives_process_death() -> io::Result<()> {
    if let Ok(stage) = std::env::var(CHILD_STAGE) {
        return checkpoint_child(stage);
    }

    for stage in [RENAMED, SUCCESSOR, RETIRING, UNLINKED] {
        let dir = tempfile::tempdir()?;
        let mut db = EntityDatabase::initialize(dir.path())?;
        assert_eq!(
            db.writer_engine_mut()?.wal_durability(),
            WalDurability::Strict
        );
        let mut tx = db.begin(4, 7)?;
        db.put(&mut tx, key(0), b"unchanged".to_vec())?;
        db.put(&mut tx, key(1), b"old".to_vec())?;
        db.put(&mut tx, key(2), b"removed".to_vec())?;
        db.commit(tx)?;
        let first = db.checkpoint()?;
        let generation = db.writer_engine_mut()?.state().active_log_generation;
        let old_wal = db.writer_engine_mut()?.wal_path()?;
        drop(db);

        let mut writer = Writer(
            Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "second_checkpoint_survives_process_death",
                    "--nocapture",
                ])
                .env_clear()
                .env(CHILD_STAGE, stage)
                .current_dir(dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let mut output = BufReader::new(writer.0.stdout.take().unwrap());
        let mut line = String::new();
        let acknowledged = loop {
            line.clear();
            assert_ne!(
                output.read_line(&mut line)?,
                0,
                "child exited before {stage}"
            );
            if let Some(sequence) = line.trim().strip_prefix(&format!("{stage} ")) {
                break sequence.parse::<u64>().unwrap();
            }
        };
        writer.0.kill()?;
        let status = writer.0.wait()?;
        assert!(!status.success());
        #[cfg(unix)]
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(acknowledged > first);

        // Inspect the selected slot before open has a chance to repair it.
        let control = ControlFile::open(dir.path())?.read_current()?;
        assert_eq!(old_wal.try_exists()?, stage != UNLINKED, "{stage}");
        if matches!(stage, RENAMED | SUCCESSOR) {
            assert_eq!(control.active_log_generation, generation);
            assert_eq!(control.checkpoint_sequence, first);
        } else {
            assert_eq!(control.active_log_generation, generation + 1);
            assert!(control.checkpoint_sequence >= acknowledged);
        }
        let mut db = EntityDatabase::open(dir.path())?;
        assert!(db.writer_engine_mut()?.state().durable_sequence >= acknowledged);
        let read = db.begin_read(4, 7)?;
        for (i, expected) in [
            (0, Some(b"unchanged".as_slice())),
            (1, Some(b"updated".as_slice())),
            (2, None),
            (3, Some(b"inserted".as_slice())),
        ] {
            assert_eq!(
                read.get(&db, &key(i))?.as_deref(),
                expected,
                "{stage} key {i}"
            );
        }
        drop(read);
        // Finish an interrupted publication, including reuse of a successor
        // whose empty file may already be present.
        assert!(db.checkpoint()? >= acknowledged);
        eprintln!("recovered {stage} at acknowledged sequence {acknowledged}");
    }
    Ok(())
}
