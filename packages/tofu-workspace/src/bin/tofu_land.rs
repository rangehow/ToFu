//! Native `tofu-land` CLI backed by `tofu_workspace::green_spine` (libgit2).
//!
//! All commands emit a single JSON document on stdout so Python orchestration
//! and CLI callers share one Rust durable-state and Git-object authority.

use std::io::{self, Write};
use std::path::PathBuf;

use tofu_workspace::green_spine;
use tofu_workspace::landing_preview::preview_landing;

fn usage() -> ! {
    eprintln!(
        "usage: tofu-land [--repo PATH] <subcommand> [options]\n\
         subcommands:\n\
           status [--target REF]\n\
           plan-batch [--target REF] [--mark-active]\n\
           advance-verified --target-sha SHA [--expected-base SHA] [--target REF] [--detail TEXT]\n\
           record-status --status STATUS --kind KIND --sha SHA --detail TEXT [--target REF]\n\
           bisect-start --base SHA --head SHA --nodeid ID [--nodeid ID ...] [--target REF]\n\
           bisect-record --probe SHA --verdict pass|fail|skip|error [--target REF]\n\
           merge-tree --ours REV --theirs REV\n\
           preview-landing --branch REV\n\
           prepare-revert --culprit REV [--onto REV] [--reason TEXT] [--no-repair-branch]\n\
           worktree-audit [--prune]"
    );
    std::process::exit(2)
}

fn err(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn take_val(args: &[String], i: &mut usize, flag: &str) -> io::Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| err(format!("{flag} requires a value")))
}

fn emit_json<T: serde::Serialize>(value: &T) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value).map_err(|e| err(e.to_string()))?;
    out.write_all(b"\n")?;
    Ok(())
}

fn run(args: &[String]) -> io::Result<()> {
    let mut i = 0;
    let mut repo = std::env::current_dir()?;
    while i < args.len() && (args[i] == "--repo" || args[i] == "-C") {
        let flag = args[i].clone();
        let val = take_val(args, &mut i, &flag)?;
        repo = PathBuf::from(val);
        i += 1;
    }
    let Some(cmd) = args.get(i).map(String::as_str) else {
        usage();
    };
    i += 1;

    match cmd {
        "status" => {
            let mut target: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--target" => target = Some(take_val(args, &mut i, "--target")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::status(&repo, target.as_deref())?)
        }
        "plan-batch" => {
            let mut target: Option<String> = None;
            let mut mark_active = false;
            while i < args.len() {
                match args[i].as_str() {
                    "--target" => target = Some(take_val(args, &mut i, "--target")?),
                    "--mark-active" => mark_active = true,
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::plan_batch(
                &repo,
                target.as_deref(),
                mark_active,
            )?)
        }
        "advance-verified" => {
            let mut target_sha: Option<String> = None;
            let mut expected_base: Option<String> = None;
            let mut target: Option<String> = None;
            let mut detail: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--target-sha" => target_sha = Some(take_val(args, &mut i, "--target-sha")?),
                    "--expected-base" => {
                        expected_base = Some(take_val(args, &mut i, "--expected-base")?)
                    }
                    "--target" => target = Some(take_val(args, &mut i, "--target")?),
                    "--detail" => detail = Some(take_val(args, &mut i, "--detail")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            let sha = target_sha.ok_or_else(|| err("--target-sha is required"))?;
            emit_json(&green_spine::advance_verified(
                &repo,
                expected_base.as_deref(),
                &sha,
                target.as_deref(),
                detail.as_deref(),
            )?)
        }
        "record-status" => {
            let mut status_name: Option<String> = None;
            let mut kind: Option<String> = None;
            let mut sha = String::new();
            let mut detail = String::new();
            let mut target: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--status" => status_name = Some(take_val(args, &mut i, "--status")?),
                    "--kind" => kind = Some(take_val(args, &mut i, "--kind")?),
                    "--sha" => sha = take_val(args, &mut i, "--sha")?,
                    "--detail" => detail = take_val(args, &mut i, "--detail")?,
                    "--target" => target = Some(take_val(args, &mut i, "--target")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::record_status(
                &repo,
                &status_name.ok_or_else(|| err("--status is required"))?,
                &kind.ok_or_else(|| err("--kind is required"))?,
                &sha,
                &detail,
                target.as_deref(),
            )?)
        }
        "bisect-start" => {
            let mut base: Option<String> = None;
            let mut head: Option<String> = None;
            let mut nodeids: Vec<String> = Vec::new();
            let mut target: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--base" => base = Some(take_val(args, &mut i, "--base")?),
                    "--head" => head = Some(take_val(args, &mut i, "--head")?),
                    "--nodeid" => nodeids.push(take_val(args, &mut i, "--nodeid")?),
                    "--target" => target = Some(take_val(args, &mut i, "--target")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::bisect_start(
                &repo,
                &base.ok_or_else(|| err("--base is required"))?,
                &head.ok_or_else(|| err("--head is required"))?,
                nodeids,
                target.as_deref(),
            )?)
        }
        "bisect-record" => {
            let mut probe: Option<String> = None;
            let mut verdict: Option<String> = None;
            let mut target: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--probe" => probe = Some(take_val(args, &mut i, "--probe")?),
                    "--verdict" => verdict = Some(take_val(args, &mut i, "--verdict")?),
                    "--target" => target = Some(take_val(args, &mut i, "--target")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::bisect_record(
                &repo,
                &probe.ok_or_else(|| err("--probe is required"))?,
                &verdict.ok_or_else(|| err("--verdict is required"))?,
                target.as_deref(),
            )?)
        }
        "merge-tree" => {
            let mut ours: Option<String> = None;
            let mut theirs: Option<String> = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--ours" => ours = Some(take_val(args, &mut i, "--ours")?),
                    "--theirs" => theirs = Some(take_val(args, &mut i, "--theirs")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::in_memory_merge(
                &repo,
                &ours.ok_or_else(|| err("--ours is required"))?,
                &theirs.ok_or_else(|| err("--theirs is required"))?,
            )?)
        }
        "preview-landing" => {
            let mut branch = None;
            while i < args.len() {
                match args[i].as_str() {
                    "--branch" => branch = Some(take_val(args, &mut i, "--branch")?),
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&preview_landing(
                &repo,
                &branch.ok_or_else(|| err("--branch is required"))?,
            )?)
        }
        "prepare-revert" => {
            let mut culprit: Option<String> = None;
            let mut onto: Option<String> = None;
            let mut reason = "reproduced test regression".to_string();
            let mut create_repair_branch = true;
            while i < args.len() {
                match args[i].as_str() {
                    "--culprit" => culprit = Some(take_val(args, &mut i, "--culprit")?),
                    "--onto" => onto = Some(take_val(args, &mut i, "--onto")?),
                    "--reason" => reason = take_val(args, &mut i, "--reason")?,
                    "--no-repair-branch" => create_repair_branch = false,
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::prepare_revert_commit(
                &repo,
                &culprit.ok_or_else(|| err("--culprit is required"))?,
                onto.as_deref(),
                &reason,
                create_repair_branch,
            )?)
        }
        "worktree-audit" => {
            let mut prune = false;
            while i < args.len() {
                match args[i].as_str() {
                    "--prune" => prune = true,
                    "--repo" | "-C" => repo = PathBuf::from(take_val(args, &mut i, "--repo")?),
                    other => return Err(err(format!("unknown option: {other}"))),
                }
                i += 1;
            }
            emit_json(&green_spine::worktree_audit(&repo, prune)?)
        }
        other => Err(err(format!("unknown subcommand: {other}"))),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(failure) = run(&args) {
        let _ = writeln!(io::stderr(), "tofu-land: {failure}");
        std::process::exit(1);
    }
}
