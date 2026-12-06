#![cfg(unix)]

use chrono::NaiveDate;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tofu_db::authority::AuthorityDatabase;
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::server::Server;
use tofu_storage_client::contract::{
    trading_market_archive, trading_storage_manifest, TRADING_BATCH, TRADING_GET, TRADING_LIST,
    TRADING_PUT,
};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageBackend, StorageV2Client};
use tofu_trading::fees::FeeBook;
use tofu_trading::market::{Bar, MarketHistory};
use tofu_trading::replay::{Decision, Intent, ReplayConfig};
use tofu_trading::risk::RiskPolicy;
use tofu_trading::session::{ReplaySession, SessionError, Status};
use tofu_trading::storage::{row_key, RepositoryError, RowWrite, TradingRepository};
use uuid::Uuid;

const TOKEN: &str = "trading-repository-loopback-fixture-token";
const OWNER: u64 = 41;
const TABLE: &str = "trading_holdings";
const PRICE_KEY: &str =
    "row|trading_sim_prices|00000000000000000000|WyI2MDA1MTkiLCIyMDI0LTAxLTA4Il0";
const LEGACY_KEY: &str = "row|trading_holdings|00000000000000000041|Wzdd";

fn client(
    backend: StorageBackend,
    port: u16,
    owner: u64,
    tenant: Option<u64>,
) -> Arc<StorageV2Client> {
    let mut config = ClientConfig::new("127.0.0.1", port, TOKEN.as_bytes(), owner, tenant);
    config.backend = backend;
    let storage = Arc::new(StorageV2Client::new(config).unwrap());
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    storage
}

#[test]
fn storage_contract_keeps_the_legacy_plugin_manifest_and_key_format() {
    let manifest = trading_storage_manifest();
    assert_eq!(manifest["namespace"], "tofu.trading");
    assert_eq!(manifest["version"], 1);
    let operations = manifest["operations"].as_array().unwrap();
    assert_eq!(
        operations
            .iter()
            .filter(|operation| operation["action"] == "legacy_scan")
            .count(),
        36
    );
    assert_eq!(row_key(OWNER, TABLE, &[json!(7)]).unwrap(), LEGACY_KEY);
    let primary = [json!(OWNER), json!("策略")];
    assert_eq!(
        row_key(OWNER, "trading_user_config", &primary).unwrap(),
        "row|trading_user_config|00000000000000000041|WzQxLCLnrZbnlaUiXQ",
    );
    assert!(row_key(OWNER, "trading_sim_prices", &[json!(7)]).is_err());
}

fn initialize(storage: Arc<StorageV2Client>) {
    let repository = TradingRepository::register(storage.clone()).unwrap();
    let frozen_old_row = json!({
        "document": {
            "key": LEGACY_KEY, "logical_table": TABLE, "owner_user_id": OWNER,
            "row": {"id":7,"user_id":OWNER,"symbol":"600519","asset_name":"legacy","shares":2.0},
            "source":"legacy-sidecar-import", "schema_version":1,
        }, "expected_version":0,
    });
    storage
        .command(
            TRADING_PUT,
            frozen_old_row.as_object(),
            Some("seed-trading-v1"),
            None,
        )
        .unwrap();
    let old = repository.get(TABLE, &[json!(7)]).unwrap().unwrap();
    assert_eq!(old.key, LEGACY_KEY);
    assert_eq!(old.data["asset_name"], "legacy");

    let new = json!({"id":7,"user_id":OWNER,"symbol":"600519","asset_name":"Rust","shares":3.0});
    let new = new.as_object().unwrap();
    let written = repository.put(TABLE, new, old.version).unwrap();
    assert_eq!(written.version, 2);
    let conflict = repository.put(TABLE, new, old.version).unwrap_err();
    assert!(
        matches!(conflict, RepositoryError::Storage(error) if error.code == "database_conflict")
    );

    let other = json!({"id":8,"user_id":OWNER + 1,"symbol":"600519"});
    assert!(matches!(
        repository.put(TABLE, other.as_object().unwrap(), 0),
        Err(RepositoryError::InvalidScope),
    ));
    let another_row = json!({"id":8,"symbol":"510300","shares":1.0});
    let trade = json!({"id":1,"symbol":"510300","shares":1.0});
    let trade_write = || RowWrite {
        table: "trading_transactions",
        data: trade.as_object().unwrap(),
        expected_version: 0,
    };
    let failed = repository
        .put_batch([
            trade_write(),
            RowWrite {
                table: TABLE,
                data: new,
                expected_version: old.version,
            },
        ])
        .unwrap_err();
    assert!(matches!(failed, RepositoryError::Storage(error) if error.code == "database_conflict"));
    assert!(repository
        .get("trading_transactions", &[json!(1)])
        .unwrap()
        .is_none());
    let settled = repository
        .put_batch([
            trade_write(),
            RowWrite {
                table: TABLE,
                data: another_row.as_object().unwrap(),
                expected_version: 0,
            },
        ])
        .unwrap();
    assert_eq!(settled.len(), 2);

    if storage.backend() == StorageBackend::Sqlite {
        let foreign = client(
            StorageBackend::Sqlite,
            storage.endpoint().1,
            OWNER + 1,
            None,
        );
        let query = json!({"key": LEGACY_KEY});
        assert_eq!(
            foreign
                .query(TRADING_GET, query.as_object(), None, None)
                .unwrap_err()
                .code,
            "database_forbidden",
        );
        let foreign_write = foreign
            .command(
                TRADING_PUT,
                frozen_old_row.as_object(),
                Some("foreign-trading-write"),
                None,
            )
            .unwrap_err();
        assert_eq!(foreign_write.code, "database_forbidden");
    }
    begin_replay(&repository);
}

fn verify_after_restart(storage: Arc<StorageV2Client>) {
    let repository = TradingRepository::register(Arc::clone(&storage)).unwrap();
    let run_id = Uuid::from_u128(1).to_string();
    let key = row_key(OWNER, "trading_replay_runs", &[json!(run_id)]).unwrap();
    let fetch = |payload: Value| {
        storage
            .query(TRADING_GET, payload.as_object(), None, None)
            .unwrap()
    };
    let status = fetch(json!({"key": key, "trading_replay_status_v1": true}));
    let retained = fetch(json!({"key": key}));
    assert_eq!(
        status["document"]["row"],
        json!({"run_id":run_id,"state":{"status":"running"}})
    );
    assert_eq!(status["document"]["owner_user_id"], OWNER);
    assert_eq!(status["version"], retained["version"]);
    assert!(retained["document"]["row"]["state"]["checkpoint"].is_string());
    assert!(status.to_string().len() < retained.to_string().len());

    let row = repository.get(TABLE, &[json!(7)]).unwrap().unwrap();
    assert_eq!(row.version, 2);
    assert_eq!(row.data["asset_name"], "Rust");
    assert_eq!(row.data["shares"], 3.0);
    let trade = repository
        .get("trading_transactions", &[json!(1)])
        .unwrap()
        .unwrap();
    assert_eq!(trade.data["symbol"], "510300");
    let first = repository.list(TABLE, None, 1).unwrap();
    assert_eq!(first.len(), 1);
    let second = repository.list(TABLE, Some(&first[0].key), 1).unwrap();
    assert_eq!(second.len(), 1);
    assert_ne!(first[0].key, second[0].key);
    assert!(repository
        .list(TABLE, Some(&second[0].key), 1)
        .unwrap()
        .is_empty());
    let foreign_key = row_key(OWNER + 1, TABLE, &[json!(7)]).unwrap();
    assert!(matches!(
        repository.list(TABLE, Some(&foreign_key), 1),
        Err(RepositoryError::InvalidScope)
    ));
    complete_replay(&repository);
}

fn date(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2024, 1, day).unwrap()
}

fn replay_input() -> (MarketHistory, ReplayConfig) {
    let market = MarketHistory::new(
        [(5, 10.0, 10.0), (8, 15.0, 17.0), (9, 12.0, 21.0)]
            .into_iter()
            .map(|(day, open, close)| Bar {
                symbol: "600519".into(),
                date: date(day),
                open: Some(open),
                close: Some(close),
            }),
    )
    .unwrap();
    let config = ReplayConfig {
        start_date: date(5),
        end_date: date(9),
        initial_capital: 1_000.0,
        max_positions: 1,
        max_position_pct: 30.0,
        min_confidence: 50.0,
        step_days: NonZeroUsize::MIN,
        risk: RiskPolicy::Fixed {
            stop_loss_pct: 99.0,
            take_profit_pct: 999.0,
        },
    };
    (market, config)
}

fn decision(intent: Intent) -> Decision {
    Decision {
        symbol: "600519".into(),
        intent,
        confidence: 99.0,
        reason: "historical fixture".into(),
    }
}

fn begin_replay(repository: &TradingRepository) {
    let (market, config) = replay_input();
    let fees = FeeBook::cost_free();
    let run_id = Uuid::from_u128(1);
    let friday_request = Uuid::from_u128(2);
    let mut session = ReplaySession::open(repository, run_id, &market, config.clone()).unwrap();
    let mut stale = ReplaySession::open(repository, run_id, &market, config.clone()).unwrap();
    let friday = session
        .settle_day(date(5), friday_request, &fees, |view| {
            assert_eq!(view.cash, 1_000.0);
            Ok(vec![decision(Intent::Buy { amount: 1_000.0 })])
        })
        .unwrap();
    assert_eq!(friday.report["executions"], json!([]));
    assert!(matches!(
        stale.settle_day(date(5), Uuid::from_u128(3), &fees, |_| panic!(
            "duplicate decision dispatch"
        )),
        Err(SessionError::Stale),
    ));
    let recovered = stale
        .settle_day(date(5), friday_request, &fees, |_| {
            panic!("decision was committed")
        })
        .unwrap();
    assert_eq!(recovered, friday);
    assert_eq!(stale.next_trading_date(), Some(date(8)));

    let cancelled_id = Uuid::from_u128(10);
    let mut running =
        ReplaySession::open(repository, cancelled_id, &market, config.clone()).unwrap();
    let mut cancelling =
        ReplaySession::open(repository, cancelled_id, &market, config.clone()).unwrap();
    let rejected = running.settle_day(date(5), Uuid::from_u128(11), &fees, |_| {
        cancelling.cancel()?;
        Ok(vec![decision(Intent::Buy { amount: 300.0 })])
    });
    assert!(
        matches!(rejected, Err(SessionError::Storage(RepositoryError::Storage(error)))
        if error.code == "database_conflict")
    );
    assert!(running.read_step(date(5)).unwrap().is_none());
    let reopened = ReplaySession::open(repository, cancelled_id, &market, config).unwrap();
    assert_eq!(reopened.status(), Status::Cancelled);
    assert_eq!(reopened.next_trading_date(), None);
}

fn complete_replay(repository: &TradingRepository) {
    let (market, config) = replay_input();
    let fees = FeeBook::cost_free();
    let run_id = Uuid::from_u128(1);
    let mut changed = config.clone();
    changed.initial_capital = 10_000.0;
    assert!(matches!(
        ReplaySession::open(repository, run_id, &market, changed),
        Err(SessionError::ChangedInputs)
    ));
    let mut session = ReplaySession::open(repository, run_id, &market, config.clone()).unwrap();
    assert_eq!(session.next_trading_date(), Some(date(8)));
    let friday = session
        .settle_day(date(5), Uuid::from_u128(2), &fees, |_| {
            panic!("stored Friday decision")
        })
        .unwrap();
    assert_eq!(friday.report["decisions"].as_array().unwrap().len(), 1);

    let monday = session
        .settle_day(date(8), Uuid::from_u128(5), &fees, |view| {
            assert_eq!(view.executions.len(), 1);
            assert_eq!(view.holdings["600519"].buy_price, 15.0);
            Ok(vec![decision(Intent::Sell)])
        })
        .unwrap();
    assert_eq!(monday.report["executions"][0]["outcome"]["shares"], 20.0);
    let final_request = Uuid::from_u128(6);
    let tuesday = session
        .settle_day(date(9), final_request, &fees, |_| Ok(Vec::new()))
        .unwrap();
    assert_eq!(tuesday.status, Status::Complete);
    assert_eq!(tuesday.report["cash"], 940.0);
    assert_eq!(tuesday.report["closed_trades"], 1);

    let mut terminal = ReplaySession::open(repository, run_id, &market, config).unwrap();
    assert_eq!(terminal.status(), Status::Complete);
    assert_eq!(
        terminal
            .settle_day(date(9), final_request, &fees, |_| panic!(
                "cannot repeat final decision"
            ))
            .unwrap(),
        tuesday
    );
    assert!(matches!(
        terminal.cancel(),
        Err(SessionError::Terminal(Status::Complete))
    ));
}

#[test]
fn sqlite_reads_legacy_rows_and_reopens_cas_writes() {
    let root = tempfile::tempdir().unwrap();
    sqlite(root.path(), |port| {
        initialize(client(StorageBackend::Sqlite, port, OWNER, None))
    });
    sqlite(root.path(), |port| {
        verify_after_restart(client(StorageBackend::Sqlite, port, OWNER, None))
    });
}

fn sqlite_connection_file(root: &Path, port: u16) -> std::path::PathBuf {
    let config = root.join("storage.json");
    std::fs::write(
        &config,
        json!({"backend":"sqlite", "protocol":"storage.v1", "host":"127.0.0.1",
        "port":port, "owner_user_id":OWNER,"token":TOKEN})
        .to_string(),
    )
    .unwrap();
    config
}

#[test]
fn trading_cli_runs_and_replays_an_owned_scenario_without_emitting_twice() {
    let root = tempfile::tempdir().unwrap();
    sqlite(root.path(), |port| {
        let config_path = sqlite_connection_file(root.path(), port);
        let run_id = Uuid::from_u128(20).to_string();
        let spec_path = root.path().join("historical replay.json");
        let (_, config) = replay_input();
        let mut scenario = json!({
            "run_id": run_id,
            "config": config,
            "zero_cost": true,
            "bars": [
                {"symbol":"600519","date":"2024-01-05","open":10.0,"close":10.0},
                {"symbol":"600519","date":"2024-01-08","open":15.0,"close":17.0},
                {"symbol":"600519","date":"2024-01-09","open":12.0,"close":21.0},
            ],
            "decisions": {
                "2024-01-05": [decision(Intent::Buy { amount:300.0 })],
                "2024-01-08": [decision(Intent::Sell)],
            },
        });
        let write = |scenario: &Value| std::fs::write(&spec_path, scenario.to_string()).unwrap();
        write(&scenario);
        let command = |action: &str| {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_tofu-trading"));
            command.arg(action).arg(&config_path);
            command
        };
        let result = command("run").arg(&spec_path).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8(result.stdout).unwrap();
        let events: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 4);
        assert_eq!(events[3]["status"], "complete");
        assert_eq!(events[2]["receipt"]["report"]["cash"], 940.0);

        let mut resumed = command("run")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        resumed
            .stdin
            .take()
            .unwrap()
            .write_all(scenario.to_string().as_bytes())
            .unwrap();
        let replay = resumed.wait_with_output().unwrap();
        assert!(
            replay.status.success(),
            "{}",
            String::from_utf8_lossy(&replay.stderr)
        );
        assert_eq!(String::from_utf8(replay.stdout).unwrap().lines().count(), 1);
        let day = command("day")
            .args([&run_id, "2024-01-09"])
            .output()
            .unwrap();
        assert!(
            day.status.success(),
            "{}",
            String::from_utf8_lossy(&day.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&day.stdout).unwrap(),
            events[2]["receipt"]
        );
        let status = command("status").arg(&run_id).output().unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&status.stdout).unwrap()["status"],
            "complete"
        );

        scenario["decisions"]["2024-01-05"][0]["confidence"] = json!(100);
        write(&scenario);
        let changed = command("run").arg(&spec_path).output().unwrap();
        assert!(!changed.status.success());
        assert!(changed.stdout.is_empty());
        assert!(String::from_utf8_lossy(&changed.stderr).contains("inputs changed"));

        let rejected_id = Uuid::from_u128(21).to_string();
        scenario["run_id"] = json!(rejected_id);
        scenario["decisions"]["2024-01-05"][0]["reason"] = json!(TOKEN);
        write(&scenario);
        let secret = command("run").arg(&spec_path).output().unwrap();
        assert!(!secret.status.success());
        assert!(secret.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&secret.stderr).contains(TOKEN));
        let repository =
            TradingRepository::register(client(StorageBackend::Sqlite, port, OWNER, None)).unwrap();
        assert!(
            tofu_trading::session::read_replay_day(&repository, Uuid::from_u128(21), date(5))
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn trading_operator_cancels_an_owned_replay_with_an_inflight_day() {
    let root = tempfile::tempdir().unwrap();
    sqlite(root.path(), |port| {
        let repository =
            TradingRepository::register(client(StorageBackend::Sqlite, port, OWNER, None)).unwrap();
        let storage = root.path().join("storage.json");
        let (market, config) = replay_input();
        let run_id = Uuid::from_u128(220);
        let fees = FeeBook::cost_free();
        let mut session =
            ReplaySession::open(&repository, run_id, &market, config.clone()).unwrap();
        let date_one = session
            .settle_day(date(5), Uuid::from_u128(221), &fees, |_| {
                Ok(vec![decision(Intent::Buy { amount: 300.0 })])
            })
            .unwrap();
        let use_owner =
            |owner| {
                std::fs::write(&storage, json!({
            "backend":"sqlite", "protocol":"storage.v1", "host":"127.0.0.1", "port":port,
            "owner_user_id":owner, "token":TOKEN,
        }).to_string()).unwrap()
            };
        let command = |action: &str| {
            std::process::Command::new(env!("CARGO_BIN_EXE_tofu-trading"))
                .arg(action)
                .arg(&storage)
                .arg(run_id.to_string())
                .output()
                .unwrap()
        };

        use_owner(OWNER + 1);
        let denied = command("cancel");
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("unavailable"));
        assert_eq!(
            tofu_trading::session::read_replay_status(&repository, run_id).unwrap(),
            Some(Status::Running)
        );
        use_owner(OWNER);
        let unsettled = session.settle_day(date(8), Uuid::from_u128(222), &fees, |_| {
            let cancelled = command("cancel");
            assert!(
                cancelled.status.success(),
                "{}",
                String::from_utf8_lossy(&cancelled.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&cancelled.stdout).unwrap()["status"],
                "cancelled"
            );
            Ok(Vec::new())
        });
        assert!(
            matches!(unsettled, Err(SessionError::Storage(RepositoryError::Storage(error)))
            if error.code == "database_conflict")
        );
        let reopened = ReplaySession::open(&repository, run_id, &market, config).unwrap();
        assert_eq!(reopened.status(), Status::Cancelled);
        assert_eq!(reopened.read_step(date(5)).unwrap(), Some(date_one));
        assert!(reopened.read_step(date(8)).unwrap().is_none());
        let cancelled_again = command("cancel");
        assert!(cancelled_again.status.success());
        let status = command("status");
        assert!(status.status.success());
        assert_eq!(cancelled_again.stdout, status.stdout);
    });
}

#[test]
fn tofudb_reads_legacy_rows_and_reopens_cas_writes() {
    let root = tempfile::tempdir().unwrap();
    drop(AuthorityDatabase::initialize(root.path()).unwrap());
    tofudb(root.path(), |port| {
        initialize(client(StorageBackend::TofuDb, port, OWNER, Some(3)))
    });
    tofudb(root.path(), |port| {
        verify_after_restart(client(StorageBackend::TofuDb, port, OWNER, Some(3)))
    });
}

fn sqlite(root: &Path, test: impl FnOnce(u16)) {
    sqlite_with_authority(root, |port, _| test(port));
}

fn sqlite_with_authority(root: &Path, test: impl FnOnce(u16, &Backend)) {
    let backend = Arc::new(Backend::start(Config::for_data_dir(root.to_owned())).unwrap());
    let server = Server::new(backend.clone(), TOKEN.into(), false);
    let listener = Server::bind().unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = server.clone();
    let accept = thread::spawn(move || worker.serve(listener));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(port, &backend)));
    server.stop();
    let _ = TcpStream::connect(("127.0.0.1", port));
    accept.join().unwrap();
    backend.close();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn tofudb(root: &Path, test: impl FnOnce(u16)) {
    let mut secret = TOKEN.as_bytes().to_vec();
    let config = DaemonConfig::new(root, OWNER, Some(3), &mut secret).unwrap();
    let (lease, controlled) = UnixStream::pair().unwrap();
    let (ready, mut publish) = UnixStream::pair().unwrap();
    ready
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let worker = thread::spawn(move || serve_supervised(config, controlled, &mut publish));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let announcement: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(announcement["type"], "storage.ready", "{announcement}");
        test(announcement["port"].as_u64().unwrap().try_into().unwrap());
    }));
    drop(lease);
    let stopped = worker.join().unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    stopped.unwrap();
}

fn archived_price(symbol: &str, day: u32, open: f64, nav: f64) -> Value {
    let archive = trading_market_archive();
    let date = date(day).to_string();
    let key = archive.row_key(symbol, &date).unwrap();
    json!({"document": {
        "key":key, "logical_table":"trading_sim_prices", "owner_user_id":0,
        "row":{"id":day,"symbol":symbol,"date":date,"open":open,"nav":nav,"close":19.0},
        "source":"legacy-sidecar-import", "schema_version":1,
    }, "expected_version":0})
}

fn legacy_price(id: i64, symbol: &str, day: u32, nav: f64) -> Value {
    let archive = trading_market_archive();
    json!({"document": {
        "key":archive.legacy_id_key(id).unwrap(), "logical_table":archive.table, "owner_user_id":0,
        "row":{"id":id,"symbol":symbol,"date":date(day).to_string(),"open":0,"nav":nav},
        "source":"legacy-sidecar-import", "schema_version":1,
    }, "expected_version":0})
}

fn seed_prices(mut store: impl FnMut(&Value)) {
    let legacy = archived_price("600519", 8, 15.0, 17.0);
    assert_eq!(legacy["document"]["key"], PRICE_KEY);
    let imported = legacy_price(7, "LEGACY", 5, 13.0);
    assert_eq!(
        imported["document"]["key"],
        "row|trading_sim_prices|00000000000000000000|Wzdd"
    );
    for row in [
        archived_price("600519", 4, 11.0, 12.0),
        archived_price("600519", 5, 10.0, 10.0),
        legacy,
        archived_price("600519", 9, 0.0, 21.0),
        archived_price("600519A", 9, 4.0, 5.0),
        imported,
        legacy_price(80, "LEGACY", 5, 14.0),
        legacy_price(2, "LEGACY", 5, -99.0),
        legacy_price(-10, "LEGACY", 8, 16.0),
        legacy_price(722, "600519", 8, 999.0),
    ] {
        store(&row);
    }
}

fn assert_archived_history(repository: &TradingRepository) {
    let bars = repository
        .archived_bars(&["600519".into()], date(5), date(9))
        .unwrap();
    assert_eq!(
        bars.iter()
            .map(|bar| (bar.date, bar.open, bar.close))
            .collect::<Vec<_>>(),
        vec![
            (date(5), Some(10.0), Some(10.0)),
            (date(8), Some(15.0), Some(17.0)),
            (date(9), None, Some(21.0))
        ],
    );
    let selected = repository
        .archived_bars(&["600519".into(), "LEGACY".into()], date(5), date(9))
        .unwrap();
    assert_eq!(selected.len(), 5);
    assert_eq!(
        selected
            .iter()
            .filter(|row| row.symbol == "LEGACY")
            .map(|row| (row.date, row.close))
            .collect::<Vec<_>>(),
        [(date(5), Some(14.0)), (date(8), Some(16.0))],
    );
    assert!(repository
        .archived_bars(&["UNKNOWN".into()], date(5), date(9))
        .is_err());
    assert!(repository
        .archived_bars(&["600519".into()], date(9), date(5))
        .is_err());
}

#[test]
fn sqlite_reads_retained_market_archive_without_granting_shared_writes() {
    let root = tempfile::tempdir().unwrap();
    sqlite_with_authority(root.path(), |port, authority| {
        let storage = client(StorageBackend::Sqlite, port, OWNER, None);
        let repository = TradingRepository::register(storage.clone()).unwrap();
        let seed = tofu_sql_authority::ops::plugins::dynamic(TRADING_PUT, "command")
            .unwrap()
            .after
            .unwrap();
        // This synthetic authority owns the legacy import. The application
        // client below has authentic owner access with no archive write port.
        seed_prices(|payload| {
            let key = payload["document"]["key"].as_str().unwrap();
            let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(payload).unwrap()));
            authority
                .command(
                    TRADING_PUT,
                    &digest,
                    Some(key),
                    &|session| {
                        seed(
                            session,
                            TRADING_PUT,
                            payload.as_object().unwrap(),
                            Value::Null,
                        )
                    },
                    Instant::now() + Duration::from_secs(30),
                    true,
                    None,
                )
                .unwrap();
        });
        assert_archived_history(&repository);
        let archive = trading_market_archive();
        let other = client(StorageBackend::Sqlite, port, OWNER + 1, None);
        assert_archived_history(&TradingRepository::register(other).unwrap());
        let forged_read = json!({"key_prefix":archive.symbol_prefix("600519").unwrap(),
            "filters":{"logical_table":"trading_holdings","owner_user_id":0},"limit":5});
        assert_eq!(
            storage
                .query(TRADING_LIST, forged_read.as_object(), None, None)
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        let attempted_write = archived_price("600519", 8, 900.0, 900.0);
        assert_eq!(
            storage
                .command(
                    TRADING_PUT,
                    attempted_write.as_object(),
                    Some("archive-put"),
                    None
                )
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        let attempted_batch = json!({"mutations":[{
            "action":"put", "document":attempted_write["document"], "expected_version":1,
        }]});
        assert_eq!(
            storage
                .command(
                    TRADING_BATCH,
                    attempted_batch.as_object(),
                    Some("archive-batch"),
                    None
                )
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        assert_archived_history(&repository);

        let config_path = sqlite_connection_file(root.path(), port);
        let spec_path = root.path().join("market replay.json");
        let run_id = Uuid::from_u128(30);
        let (_, config) = replay_input();
        let mut scenario = json!({
            "run_id":run_id.to_string(), "config":config, "zero_cost":true,
            "archive_symbols":["600519"],
            "decisions":{"2024-01-05":[decision(Intent::Buy { amount:300.0 })]},
        });
        let run = |scenario: &Value| {
            std::fs::write(&spec_path, scenario.to_string()).unwrap();
            std::process::Command::new(env!("CARGO_BIN_EXE_tofu-trading"))
                .arg("run")
                .arg(&config_path)
                .arg(&spec_path)
                .output()
                .unwrap()
        };
        let result = run(&scenario);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8(result.stdout).unwrap();
        let events: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[3]["status"], "complete");
        assert_eq!(events[2]["receipt"]["report"]["cash"], 1120.0);

        let retry = run(&scenario);
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8_lossy(&retry.stderr)
        );
        assert_eq!(String::from_utf8(retry.stdout).unwrap().lines().count(), 1);
        scenario["bars"] = json!([]);
        let mixed = run(&scenario);
        assert!(!mixed.status.success());
        assert!(String::from_utf8_lossy(&mixed.stderr).contains("exactly one"));
    });
}

#[test]
fn tofudb_reads_retained_market_archive_after_restart() {
    let root = tempfile::tempdir().unwrap();
    drop(AuthorityDatabase::initialize(root.path()).unwrap());
    tofudb(root.path(), |port| {
        let storage = client(StorageBackend::TofuDb, port, OWNER, Some(3));
        TradingRepository::register(storage.clone()).unwrap();
        seed_prices(|payload| {
            let key = payload["document"]["key"].as_str().unwrap();
            storage
                .command(TRADING_PUT, payload.as_object(), Some(key), None)
                .unwrap();
        });
    });
    tofudb(root.path(), |port| {
        let storage = client(StorageBackend::TofuDb, port, OWNER, Some(3));
        assert_archived_history(&TradingRepository::register(storage).unwrap());
    });
}

fn verify_managed_replay(root: &Path, storage: Arc<StorageV2Client>, binding: &Path) {
    use tofu_storage_client::trading_replay_job::{self as replay_job, WorkerOutcome};
    use tofu_trading::session::{read_replay_day, read_replay_status};

    let (_, configuration) = replay_input();
    let run_id = Uuid::from_u128(300);
    let run = run_id.to_string();
    let (input_id, task_payload) = replay_job::payload(
        json!({
            "run_id": run, "config": configuration, "zero_cost": true,
            "bars":[
                {"symbol":"600519","date":"2024-01-05","open":10,"close":10},
                {"symbol":"600519","date":"2024-01-08","open":15,"close":17},
                {"symbol":"600519","date":"2024-01-09","open":12,"close":21}
            ],
            "decisions":{
                "2024-01-05":[decision(Intent::Buy{amount:300.0})],
                "2024-01-08":[decision(Intent::Sell)]
            }
        })
        .as_object()
        .unwrap()
        .clone(),
    )
    .unwrap();
    assert_eq!(input_id, run);
    let task = replay_job::task_id(OWNER, &run).unwrap();
    let tenant = storage
        .tenant_id()
        .map(|id| id.to_string())
        .unwrap_or_default();
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let send = |operation: &str, id: &str, payload: Value| {
        storage
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    };
    let enqueued = send(
        "worker_job.enqueue",
        "trading-replay-test-enqueue",
        json!({"user_id":OWNER,"tenant_id":tenant,"task_id":task,"task_kind":replay_job::kind(),
               "idempotency_key":task,"now_ms":now(),"payload":task_payload}),
    );
    assert_eq!(enqueued["job"]["taskId"], task);
    let worker = "trading-replay-real-worker";
    let claimed = send(
        "worker_job.claim_next",
        "trading-replay-test-claim",
        json!({"user_id":OWNER,"worker_id":worker,"task_kinds":[replay_job::kind()],
               "now_ms":now(),"lease_ms":60_000}),
    );
    assert_eq!(claimed["taskId"], task);
    let fence = claimed["fencingToken"].as_u64().unwrap();
    let witness = replay_job::authority_witness(&storage);
    let run_process = |attempt: u64, binding_witness: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tofu-trading"))
            .current_dir(root)
            .arg(replay_job::worker_command())
            .arg(binding)
            .args([&task, worker, &attempt.to_string(), binding_witness])
            .output()
            .unwrap();
        assert!(output.stdout.is_empty());
        let code = output.status.code().unwrap();
        WorkerOutcome::from_exit_code(code).unwrap()
    };
    assert_eq!(run_process(fence, "wrong-storage"), WorkerOutcome::Retry);
    assert_eq!(run_process(fence + 1, &witness), WorkerOutcome::Retry);
    let repository = TradingRepository::register(Arc::clone(&storage)).unwrap();
    assert_eq!(read_replay_status(&repository, run_id).unwrap(), None);
    assert_eq!(run_process(fence, &witness), WorkerOutcome::Completed);
    let first = read_replay_day(&repository, run_id, date(5))
        .unwrap()
        .unwrap();
    let settled = read_replay_day(&repository, run_id, date(9))
        .unwrap()
        .unwrap();
    assert_eq!(settled.report["cash"], 940.0);
    assert_eq!(settled.status, Status::Complete);
    assert_eq!(run_process(fence, &witness), WorkerOutcome::Completed);
    assert_eq!(
        read_replay_day(&repository, run_id, date(5)).unwrap(),
        Some(first)
    );
    assert_eq!(
        read_replay_day(&repository, run_id, date(9)).unwrap(),
        Some(settled)
    );
    let finished = send(
        "worker_job.complete",
        "trading-replay-test-completed",
        json!({"user_id":OWNER,"task_id":task,"worker_id":worker,"fencing_token":fence,
               "now_ms":now(),"terminal_status":"succeeded","result_ref":task,"error":{}}),
    );
    assert_eq!(finished["job"]["status"], "succeeded");
    assert_eq!(run_process(fence, &witness), WorkerOutcome::Retry);
}

#[test]
fn sqlite_runs_the_real_managed_replay_under_its_live_claim() {
    let root = tempfile::tempdir().unwrap();
    sqlite(root.path(), |port| {
        let binding = sqlite_connection_file(root.path(), port);
        verify_managed_replay(
            root.path(),
            client(StorageBackend::Sqlite, port, OWNER, None),
            &binding,
        );
    });
}

#[test]
fn tofudb_runs_the_real_managed_replay_under_its_live_claim() {
    let root = tempfile::tempdir().unwrap();
    drop(AuthorityDatabase::initialize(root.path()).unwrap());
    tofudb(root.path(), |port| {
        let binding = root.path().join("managed-storage.json");
        std::fs::write(
            &binding,
            json!({"host":"127.0.0.1","port":port,"token":TOKEN,
            "ownerId":OWNER,"tenantId":3})
            .to_string(),
        )
        .unwrap();
        verify_managed_replay(
            root.path(),
            client(StorageBackend::TofuDb, port, OWNER, Some(3)),
            &binding,
        );
    });
}

#[test]
fn managed_cancellation_retains_the_accepted_day_and_closes_the_next_step() {
    use std::cell::Cell;
    use tofu_trading::scenario::{run_controlled, ScenarioEvent};
    use tofu_trading::session::{cancel_replay, read_replay_day, read_replay_status};

    let root = tempfile::tempdir().unwrap();
    sqlite(root.path(), |port| {
        let client = client(StorageBackend::Sqlite, port, OWNER, None);
        let open =
            || TradingRepository::register(Arc::clone(&client)).map_err(|error| error.to_string());
        let (_, config) = replay_input();
        let run_id = Uuid::from_u128(311);
        let scenario = serde_json::to_vec(&json!({
            "run_id":run_id.to_string(),"config":config,"zero_cost":true,
            "bars":[
                {"symbol":"600519","date":"2024-01-05","open":10,"close":10},
                {"symbol":"600519","date":"2024-01-08","open":15,"close":17},
                {"symbol":"600519","date":"2024-01-09","open":12,"close":21}
            ],
        }))
        .unwrap();
        let first = Cell::new(false);
        let terminal = Cell::new(0);
        let status = run_controlled(
            &scenario,
            open,
            || Ok(!first.get()),
            |event| {
                match event {
                    ScenarioEvent::Day { receipt, .. } => {
                        assert_eq!(receipt.date, date(5));
                        first.set(true);
                    }
                    ScenarioEvent::Run { status, .. } => {
                        assert_eq!(status, Status::Cancelled);
                        terminal.set(terminal.get() + 1);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(status, Status::Cancelled);
        assert_eq!(terminal.get(), 1);
        let repository = open().unwrap();
        assert_eq!(
            read_replay_status(&repository, run_id).unwrap(),
            Some(Status::Cancelled)
        );
        assert!(read_replay_day(&repository, run_id, date(5))
            .unwrap()
            .is_some());
        assert!(read_replay_day(&repository, run_id, date(8))
            .unwrap()
            .is_none());
        assert_eq!(
            run_controlled(
                &scenario,
                open,
                || Ok(true),
                |event| {
                    assert!(matches!(
                        event,
                        ScenarioEvent::Run {
                            status: Status::Cancelled,
                            ..
                        }
                    ));
                    Ok(())
                }
            )
            .unwrap(),
            Status::Cancelled
        );

        let other_id = Uuid::from_u128(312);
        let mut other_scenario: Value = serde_json::from_slice(&scenario).unwrap();
        other_scenario["run_id"] = json!(other_id.to_string());
        let mut events = Vec::new();
        let status = run_controlled(
            &serde_json::to_vec(&other_scenario).unwrap(),
            open,
            || Ok(true),
            |event| {
                match event {
                    ScenarioEvent::Day { receipt, .. } => {
                        events.push(format!("accepted {}", receipt.date));
                        assert_eq!(
                            cancel_replay(&repository, other_id).unwrap(),
                            Some(Status::Cancelled)
                        );
                    }
                    ScenarioEvent::Run { status, .. } => {
                        assert_eq!(status, Status::Cancelled);
                        events.push("cancelled".into());
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(status, Status::Cancelled);
        assert_eq!(events, ["accepted 2024-01-05", "cancelled"]);
        assert!(read_replay_day(&repository, other_id, date(8))
            .unwrap()
            .is_none());
    });
}
