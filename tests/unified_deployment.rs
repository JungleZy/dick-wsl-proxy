//! Exercise a complete switchover without consuming a real user's account lock,
//! credentials, controller, machine catalog or Windows login registration.
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use wsl_proxyctl::{
    deployment::{self, HANDOFF, Handoff, STORE},
    update::file_sha256,
};

#[test]
fn packaged_wsl_and_hyperv_share_the_final_store_after_the_old_tree_is_gone() {
    let tmp = std::env::temp_dir().join(format!("desktop-switch-{}", uuid::Uuid::new_v4()));
    let old = tmp.join("previous");
    let app = tmp.join("current");
    fs::create_dir(&tmp).unwrap();
    fs::create_dir(&old).unwrap();
    fs::create_dir(&app).unwrap();
    let standby = app.join(STORE);
    let previous = old.join(STORE);
    let manifest = json!({
        "product":"wsl-proxy","version":env!("CARGO_PKG_VERSION"),
        "verification":{"environment_api":deployment::ENVIRONMENT_API}
    });
    fs::write(app.join("release.json"), manifest.to_string()).unwrap();
    let live = Connection::open(&previous).unwrap();
    live.execute_batch(
        "CREATE TABLE desktop_state(id INTEGER PRIMARY KEY,revision INTEGER,profile_json TEXT);
        INSERT INTO desktop_state VALUES (1,7,'{}');
        CREATE TABLE environment_residential(id INTEGER PRIMARY KEY, protocol TEXT);
        INSERT INTO environment_residential VALUES (1,'socks5');",
    )
    .unwrap();
    live.execute("VACUUM INTO ?1", [standby.to_str().unwrap()])
        .unwrap();
    let marker = Handoff {
        source: old.clone(),
        controller_sha256: "a".repeat(64),
        snapshot_sha256: file_sha256(&standby).unwrap(),
    };
    fs::write(app.join(HANDOFF), serde_json::to_vec(&marker).unwrap()).unwrap();
    assert_eq!(
        deployment::installed_policy(&app).unwrap(),
        Some(previous.clone())
    );
    live.execute_batch(
        r#"PRAGMA journal_mode=WAL;
        UPDATE desktop_state SET revision=8,profile_json='{"direct_domains":["sample.invalid"]}';
        INSERT INTO environment_residential VALUES(2,'socks5');"#,
    )
    .unwrap();
    drop(live);

    // An unavailable source must leave the marker and standby intact.
    let away = tmp.join("offline");
    fs::rename(&old, &away).unwrap();
    assert!(deployment::finish_handoff(&app).is_err());
    assert!(deployment::pending(&app).unwrap().is_some());
    assert_eq!(file_sha256(&standby).unwrap(), marker.snapshot_sha256);
    fs::rename(&away, &old).unwrap();

    let before = file_sha256(&previous).unwrap();
    deployment::finish_handoff(&app).unwrap();
    assert_eq!(file_sha256(&previous).unwrap(), before);
    assert!(deployment::pending(&app).unwrap().is_none());
    fs::remove_dir_all(&old).unwrap();
    deployment::finish_handoff(&app).unwrap();
    let policy = deployment::installed_policy(&app).unwrap().unwrap();
    assert_eq!(policy, standby);
    let db =
        Connection::open_with_flags(policy, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let result:(i64,String,i64)=db.query_row("SELECT revision,profile_json,(SELECT COUNT(*) FROM environment_residential) FROM desktop_state WHERE id=1",[],|row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
    assert_eq!(
        result,
        (8, r#"{"direct_domains":["sample.invalid"]}"#.to_owned(), 2)
    );
    drop(db);
    fs::remove_dir_all(tmp).unwrap();
}
