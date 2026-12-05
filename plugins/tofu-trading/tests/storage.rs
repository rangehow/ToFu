#![cfg(unix)]

use chrono::NaiveDate;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tofu_db::authority::AuthorityDatabase;
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::server::Server;
use tofu_storage_client::contract::{trading_storage_manifest, TRADING_GET, TRADING_PUT};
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
    let repository = TradingRepository::register(storage).unwrap();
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
    let backend = Arc::new(Backend::start(Config::for_data_dir(root.to_owned())).unwrap());
    let server = Server::new(backend.clone(), TOKEN.into(), false);
    let listener = Server::bind().unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = server.clone();
    let accept = thread::spawn(move || worker.serve(listener));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(port)));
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
