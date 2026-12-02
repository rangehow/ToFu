//! Quickstart: open a store, fork 64 COW branches, write concurrently, diff/merge, verify offline.
use std::{sync::Arc, thread};
use tofu_engine::{BranchOrigin, ConflictPolicy, EngineConfig, Scope, TofuEngine, MAIN_BRANCH};

fn main() -> tofu_engine::Result<()> {
    let dir = std::env::temp_dir().join(format!("tofu-engine-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let scope = Scope::new("demo-tenant", "alice")?;
    let db = Arc::new(TofuEngine::open(&dir, EngineConfig::default())?);

    let mut tx = db.begin_tx(&scope, MAIN_BRANCH)?;
    for k in 0..128u32 { tx.put(format!("doc:{k:04}"), b"baseline"); }
    db.commit_tx(tx)?;

    for i in 0..64u32 {
        db.create_branch(&scope, &format!("agent-{i:02}"), BranchOrigin::Branch(MAIN_BRANCH.into()))?;
    }
    let workers: Vec<_> = (0..8u32).map(|w| {
        let (db, scope) = (Arc::clone(&db), scope.clone());
        thread::spawn(move || -> tofu_engine::Result<()> {
            for i in (w * 8)..((w + 1) * 8) {
                let mut tx = db.begin_tx(&scope, &format!("agent-{i:02}"))?;
                tx.put(format!("result:{i:02}"), format!("ok-{i:02}"));
                db.commit_tx(tx)?;
            }
            Ok(())
        })
    }).collect();
    for h in workers { h.join().expect("worker panicked")?; }

    let (diffs, stats) = db.diff_branches(&scope, MAIN_BRANCH, "agent-00")?;
    let merged = db.merge_branch(&scope, "agent-00", MAIN_BRANCH, ConflictPolicy::AbortOnConflict)?;
    println!("diff={} (skipped {} subtrees), merged={}", diffs.len(), stats.subtrees_skipped, merged.merged);
    drop(db);
    let report = TofuEngine::verify_offline(&dir, None)?;
    println!("offline verify OK: {} branches, {} blocks", report.branches_verified, report.blocks_verified);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
