//! Exercise the production Room query against SQLite using the exported schema.

use regex::Regex;
use rusqlite::{named_params, types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::BTreeMap;

const SOURCE: &str =
    include_str!("../../../android/app/src/main/java/com/tofu/client/data/Profile.kt");
const SCHEMA: &str =
    include_str!("../../../android/app/schemas/com.tofu.client.data.ProfileDatabase/3.json");
const OLD_URL: &str = "https://old.test/proxy/15005/";
const OLD_AUTH: &str = "CODE_SERVER_PASSWORD";

struct Save<'a> {
    expected_alias: &'a str,
    expected_path: Option<&'a str>,
    url: &'a str,
    auth_type: &'a str,
    path: Option<&'a str>,
}

impl Default for Save<'_> {
    fn default() -> Self {
        Self {
            expected_alias: "old",
            expected_path: None,
            url: OLD_URL,
            auth_type: OLD_AUTH,
            path: None,
        }
    }
}

struct Fixture {
    db: Connection,
    query: String,
}

impl Fixture {
    fn new() -> Self {
        let db = Connection::open_in_memory().unwrap();
        let schema: Value = serde_json::from_str(SCHEMA).unwrap();
        let profiles = schema["database"]["entities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entity| entity["tableName"] == "profiles")
            .unwrap();
        let create = profiles["createSql"]
            .as_str()
            .unwrap()
            .replace("${TABLE_NAME}", "profiles");
        db.execute(&create, []).unwrap();
        db.execute(
            "ALTER TABLE profiles ADD COLUMN concurrent_owner_data TEXT",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO profiles (id, alias, base_url, auth_type, instance_uuid, project_path, \
             cookie_host, last_used_at, concurrent_owner_data) \
             VALUES (1, 'old', ?1, ?2, 'old-instance', NULL, 'old.test', 42, 'preserve')",
            [OLD_URL, OLD_AUTH],
        )
        .unwrap();
        let annotation =
            Regex::new(r#"@Query\("([^"\n]+)"\)\s+suspend fun saveConnectionIfCurrent\("#).unwrap();
        let query = annotation.captures(SOURCE).expect("production DAO query")[1].to_owned();
        Self { db, query }
    }

    fn row(&self) -> Option<BTreeMap<String, SqlValue>> {
        let mut statement = self
            .db
            .prepare("SELECT * FROM profiles WHERE id=1")
            .unwrap();
        let names: Vec<String> = statement
            .column_names()
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        statement
            .query_row([], |row| {
                names
                    .into_iter()
                    .enumerate()
                    .map(|(index, name)| Ok((name, row.get(index)?)))
                    .collect()
            })
            .optional()
            .unwrap()
    }

    fn save(&self, request: Save<'_>) -> usize {
        self.db
            .execute(
                &self.query,
                named_params! {
                    ":id": 1,
                    ":expectedUrl": OLD_URL,
                    ":expectedAlias": request.expected_alias,
                    ":expectedAuthType": OLD_AUTH,
                    ":expectedProjectPath": request.expected_path,
                    ":alias": "renamed",
                    ":baseUrl": request.url,
                    ":authType": request.auth_type,
                    ":instanceUuid": "old-instance",
                    ":projectPath": request.path,
                },
            )
            .unwrap()
    }
}

#[test]
fn same_connection_save_preserves_current_session_and_other_columns() {
    let fixture = Fixture::new();
    fixture
        .db
        .execute(
            "UPDATE profiles SET cookie_host='fresh.test', last_used_at=999",
            [],
        )
        .unwrap();
    let mut expected = fixture.row().unwrap();
    expected.insert("alias".into(), "renamed".to_owned().into());
    assert_eq!(fixture.save(Save::default()), 1);
    assert_eq!(fixture.row().unwrap(), expected);
}

#[test]
fn url_or_auth_change_clears_the_cookie_host() {
    for (url, auth_type) in [
        ("https://new.test/dev/proxy/15006/", OLD_AUTH),
        (OLD_URL, "NONE"),
    ] {
        let fixture = Fixture::new();
        let mut expected = fixture.row().unwrap();
        expected.insert("alias".into(), "renamed".to_owned().into());
        expected.insert("base_url".into(), url.to_owned().into());
        expected.insert("auth_type".into(), auth_type.to_owned().into());
        expected.insert("cookie_host".into(), SqlValue::Null);
        assert_eq!(
            fixture.save(Save {
                url,
                auth_type,
                ..Default::default()
            }),
            1
        );
        assert_eq!(fixture.row().unwrap(), expected);
    }
}

#[test]
fn a_stale_save_preserves_concurrent_changes() {
    for (column, value) in [
        ("alias", "foreign"),
        ("base_url", "https://foreign.test/"),
        ("auth_type", "NONE"),
        ("project_path", "/foreign/project"),
    ] {
        let fixture = Fixture::new();
        fixture
            .db
            .execute(&format!("UPDATE profiles SET {column}=?1"), [value])
            .unwrap();
        let before = fixture.row();
        assert_eq!(fixture.save(Save::default()), 0, "{column}");
        assert_eq!(fixture.row(), before);
    }
}

#[test]
fn nullable_project_path_requires_an_exact_match() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.save(Save {
            path: Some("/new/project"),
            ..Default::default()
        }),
        1
    );
    assert_eq!(
        fixture.row().unwrap()["project_path"],
        SqlValue::Text("/new/project".into())
    );
    assert_eq!(
        fixture.save(Save {
            expected_alias: "renamed",
            ..Default::default()
        }),
        0
    );
    assert_eq!(
        fixture.save(Save {
            expected_alias: "renamed",
            expected_path: Some("/new/project"),
            ..Default::default()
        }),
        1
    );
    assert_eq!(fixture.row().unwrap()["project_path"], SqlValue::Null);
}

#[test]
fn a_url_save_preserves_profiles_changed_to_local_or_ssh() {
    for kind in ["LOCAL", "SSH"] {
        let fixture = Fixture::new();
        fixture
            .db
            .execute("UPDATE profiles SET kind=?1", [kind])
            .unwrap();
        let before = fixture.row();
        assert_eq!(fixture.save(Save::default()), 0, "{kind}");
        assert_eq!(fixture.row(), before);
    }
}

#[test]
fn a_save_cannot_resurrect_a_deleted_profile() {
    let fixture = Fixture::new();
    fixture
        .db
        .execute("DELETE FROM profiles WHERE id=1", [])
        .unwrap();
    assert_eq!(fixture.save(Save::default()), 0);
    assert!(fixture.row().is_none());
}
