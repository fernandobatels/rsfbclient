//!
//! Rust Firebird Client
//!
//! Services API tests
//!
//! The Services API needs a remote server, so unlike the other test
//! modules these are plain feature-gated tests rather than
//! mk_tests_default! copies: they run against the native service manager
//! when a native client is compiled in, and against the pure Rust one
//! otherwise.
//!
//! Note that every path handed to a service action is a SERVER path;
//! the tests use relative paths, which the server resolves against its
//! own environment — the same convention the database tests use.

#![cfg(all(
    any(
        feature = "linking",
        feature = "dynamic_loading",
        feature = "pure_rust"
    ),
    not(feature = "embedded_tests")
))]

use crate::services::*;
use crate::*;
use rsfbclient_core::ibase;

#[cfg(feature = "linking")]
fn svc() -> Result<ServiceManager, FbError> {
    ServiceManager::builder()
        .host("localhost")
        .user("SYSDBA")
        .pass("masterkey")
        .attach()
}

#[cfg(all(feature = "dynamic_loading", not(feature = "linking")))]
fn svc() -> Result<ServiceManager, FbError> {
    #[cfg(target_os = "linux")]
    let libfbclient = "libfbclient.so";
    #[cfg(target_os = "windows")]
    let libfbclient = "fbclient.dll";
    #[cfg(target_os = "macos")]
    let libfbclient = "libfbclient.dylib";

    ServiceManager::builder()
        .host("localhost")
        .user("SYSDBA")
        .pass("masterkey")
        .with_dyn_load(libfbclient)
        .attach()
}

#[cfg(not(any(feature = "linking", feature = "dynamic_loading")))]
fn svc() -> Result<ServiceManager, FbError> {
    ServiceManager::builder()
        .host("localhost")
        .user("SYSDBA")
        .pass("masterkey")
        .pure_rust()
        .attach()
}

#[cfg(not(any(feature = "linking", feature = "dynamic_loading")))]
fn cbuilder() -> builders::PureRustConnectionBuilder {
    crate::builder_pure_rust()
}

#[cfg(feature = "linking")]
fn cbuilder() -> builders::NativeConnectionBuilder<builders::DynLink, builders::ConnRemote> {
    crate::builder_native().with_dyn_link().with_remote()
}

#[cfg(all(feature = "dynamic_loading", not(feature = "linking")))]
fn cbuilder() -> builders::NativeConnectionBuilder<builders::DynLoad, builders::ConnRemote> {
    #[cfg(target_os = "linux")]
    let libfbclient = "libfbclient.so";
    #[cfg(target_os = "windows")]
    let libfbclient = "fbclient.dll";
    #[cfg(target_os = "macos")]
    let libfbclient = "libfbclient.dylib";

    crate::builder_native()
        .with_dyn_load(libfbclient)
        .with_remote()
}

#[test]
fn server_version() -> Result<(), FbError> {
    let mut svc = svc()?;
    let version = svc.server_version()?;

    // e.g. "LI-V4.0.2.2816 Firebird 4.0" — don't tie the test to a
    // specific version, only to the response being a plausible
    // version string.
    assert!(!version.is_empty(), "server version came back empty");
    assert!(
        version.contains("Firebird") || version.chars().any(|c| c.is_ascii_digit()),
        "unexpected server version string: {}",
        version
    );

    Ok(())
}

#[test]
fn backup_restore_roundtrip() -> Result<(), FbError> {
    let db = "test_svc_roundtrip.fdb";
    let fbk = "test_svc_roundtrip.fbk";
    let restored = "test_svc_roundtrip_restored.fdb";

    // 1. a database with known content
    {
        let mut conn = cbuilder()
            .db_name(db)
            .user("SYSDBA")
            .pass("masterkey")
            .connect()
            .or_else(|_| {
                cbuilder()
                    .db_name(db)
                    .user("SYSDBA")
                    .pass("masterkey")
                    .create_database()
            })?;
        let _ = conn.execute("drop table svc_probe", ());
        conn.execute("create table svc_probe (id int, name varchar(20))", ())?;
        conn.execute("insert into svc_probe values (1, 'alpha')", ())?;
        conn.execute("insert into svc_probe values (2, 'beta')", ())?;
        conn.commit()?;
        conn.close()?;
    }

    // 2. verbose backup: the gbak log must actually stream
    let mut svc = svc()?;
    let mut lines = 0usize;
    svc.backup_with_output(db, fbk, SvcBackupOptions::default(), |_line| lines += 1)?;
    assert!(lines > 0, "verbose backup produced no output lines");

    // 3. restore to a new name (replace, so reruns are stable)
    let opts = SvcRestoreOptions {
        replace: true,
        ..SvcRestoreOptions::default()
    };
    svc.restore(fbk, restored, opts)?;
    svc.detach()?;

    // 4. the restored copy has the data
    let mut conn = cbuilder()
        .db_name(restored)
        .user("SYSDBA")
        .pass("masterkey")
        .connect()?;
    let rows: Vec<(i32, String)> = conn.query("select id, name from svc_probe order by id", ())?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], (1, "alpha".to_string()));
    assert_eq!(rows[1], (2, "beta".to_string()));
    conn.drop_database()?;

    Ok(())
}

#[test]
fn restore_without_replace_fails_on_existing() -> Result<(), FbError> {
    let db = "test_svc_noreplace.fdb";
    let fbk = "test_svc_noreplace.fbk";

    {
        let conn = cbuilder()
            .db_name(db)
            .user("SYSDBA")
            .pass("masterkey")
            .connect()
            .or_else(|_| {
                cbuilder()
                    .db_name(db)
                    .user("SYSDBA")
                    .pass("masterkey")
                    .create_database()
            })?;
        conn.close()?;
    }

    let mut svc = svc()?;
    svc.backup(db, fbk, SvcBackupOptions::default())?;

    // restoring over the still-existing source without replace must
    // fail — the isc_spb_res_create semantics
    let result = svc.restore(fbk, db, SvcRestoreOptions::default());
    assert!(
        result.is_err(),
        "restore without replace over an existing database should fail"
    );

    Ok(())
}

#[test]
fn backup_and_restore_can_filter_table_data_and_use_parallel_workers() -> Result<(), FbError> {
    let db = "test_svc_filtered.fdb";
    let partial = "test_svc_filtered.fbk";
    let full = "test_svc_filtered_full.fbk";
    let restored = "test_svc_filtered_restored.fdb";
    let mut source = cbuilder()
        .db_name(db)
        .connect()
        .or_else(|_| cbuilder().db_name(db).create_database())?;
    let (version,): (String,) = source
        .query_first(
            "SELECT RDB$GET_CONTEXT('SYSTEM', 'ENGINE_VERSION') FROM RDB$DATABASE",
            (),
        )?
        .expect("the server reports an engine version");
    let major = version
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .expect("Firebird engine version starts with the major version");
    if major < 4 {
        return source.drop_database();
    }

    let mut svc = svc()?;
    // The Firebird 4 CI image ships Beta 2. Its Services API accepts
    // SKIP_DATA, but INCLUDE_DATA needs the released Firebird 4 or later.
    let include = major >= 5 || !svc.server_version()?.contains("-T4.");
    let include_data = include.then(|| "KEEP%".to_string());
    let skip_data = if include {
        "KEEP_SKIP"
    } else {
        "KEEP_SKIP|OMIT_DATA"
    };
    let workers = (major >= 5).then_some(2);
    for table in ["KEEP_DATA", "KEEP_SKIP", "OMIT_DATA"] {
        let _ = source.execute(&format!("DROP TABLE {table}"), ());
        source.execute(&format!("CREATE TABLE {table} (ID INT PRIMARY KEY)"), ())?;
        source.execute(&format!("INSERT INTO {table} VALUES (7)"), ())?;
    }
    source.close()?;

    svc.backup(
        db,
        partial,
        SvcBackupOptions {
            include_data: include_data.clone(),
            skip_data: Some(skip_data.into()),
            parallel_workers: workers,
            ..SvcBackupOptions::default()
        },
    )?;
    svc.backup(db, full, SvcBackupOptions::default())?;
    for (archive, options) in [
        (
            partial,
            SvcRestoreOptions {
                replace: true,
                parallel_workers: workers,
                ..SvcRestoreOptions::default()
            },
        ),
        (
            full,
            SvcRestoreOptions {
                replace: true,
                include_data,
                skip_data: Some(skip_data.into()),
                parallel_workers: workers,
                ..SvcRestoreOptions::default()
            },
        ),
    ] {
        svc.restore(archive, restored, options)?;
        let mut conn = cbuilder().db_name(restored).connect()?;
        let rows: Vec<(i32,)> = conn.query("SELECT ID FROM KEEP_DATA", ())?;
        assert_eq!(rows, [(7,)]);
        for table in ["KEEP_SKIP", "OMIT_DATA"] {
            let rows: Vec<(i32,)> = conn.query(&format!("SELECT ID FROM {table}"), ())?;
            assert!(rows.is_empty(), "{table} rows must be skipped");
        }
        conn.drop_database()?;
    }
    cbuilder().db_name(db).connect()?.drop_database()?;
    Ok(())
}

/// A database the raw-action tests can point the service manager at.
fn scratch_db(db: &str) -> Result<(), FbError> {
    let conn = cbuilder()
        .db_name(db)
        .user("SYSDBA")
        .pass("masterkey")
        .connect()
        .or_else(|_| {
            cbuilder()
                .db_name(db)
                .user("SYSDBA")
                .pass("masterkey")
                .create_database()
        })?;
    conn.close()
}

/// Drain an action's output through the raw query, as `gstat -se` does.
fn raw_lines(svc: &mut ServiceManager) -> Result<Vec<String>, FbError> {
    let mut lines = Vec::new();
    loop {
        let mut buffer = [0u8; 4096];
        svc.query(&[], &[ibase::isc_info_svc_line as u8], &mut buffer)?;
        if buffer[0] != ibase::isc_info_svc_line as u8 {
            return Ok(lines);
        }
        let len = u16::from_le_bytes([buffer[1], buffer[2]]) as usize;
        if len == 0 {
            return Ok(lines);
        }
        lines.push(String::from_utf8_lossy(&buffer[3..3 + len]).into_owned());
    }
}

/// The builder [svc] attaches with, before `attach`.
fn svc_builder() -> ServiceManagerBuilder {
    let mut builder = ServiceManager::builder();
    builder.host("localhost").user("SYSDBA").pass("masterkey");
    #[cfg(not(any(feature = "linking", feature = "dynamic_loading")))]
    builder.pure_rust();
    #[cfg(all(feature = "dynamic_loading", not(feature = "linking")))]
    builder.with_dyn_load(if cfg!(target_os = "linux") {
        "libfbclient.so"
    } else if cfg!(target_os = "windows") {
        "fbclient.dll"
    } else {
        "libfbclient.dylib"
    });
    builder
}

#[test]
fn wrong_password_fails_to_attach() {
    let result = svc_builder().pass("not-the-password").attach();
    assert!(result.is_err(), "a wrong password must not attach");
}

#[test]
fn raw_query_answers_the_server_version_item() -> Result<(), FbError> {
    let mut svc = svc()?;
    let version = svc.server_version()?;

    let mut buffer = [0u8; 1024];
    svc.query(
        &[],
        &[ibase::isc_info_svc_server_version as u8],
        &mut buffer,
    )?;
    assert_eq!(buffer[0], ibase::isc_info_svc_server_version as u8);
    let len = u16::from_le_bytes([buffer[1], buffer[2]]) as usize;
    assert_eq!(String::from_utf8_lossy(&buffer[3..3 + len]), version);
    assert_eq!(buffer[3 + len], ibase::isc_info_end as u8);

    svc.detach()
}

#[test]
fn raw_start_runs_an_action_and_query_reads_its_output() -> Result<(), FbError> {
    let db = "test_svc_raw_stats.fdb";
    scratch_db(db)?;

    // gstat -h: the action byte, the database (2-byte length) and the
    // options (4-byte little-endian value).
    let mut request = vec![ibase::isc_action_svc_db_stats as u8];
    request.push(ibase::isc_spb_dbname as u8);
    request.extend_from_slice(&(db.len() as u16).to_le_bytes());
    request.extend_from_slice(db.as_bytes());
    request.push(ibase::isc_spb_options as u8);
    request.extend_from_slice(&(ibase::isc_spb_sts_hdr_pages as u32).to_le_bytes());

    let mut svc = svc()?;
    svc.start(&request)?;
    let lines = raw_lines(&mut svc)?;
    assert!(
        lines.iter().any(|line| line.contains("header page")),
        "gstat -h output did not reach the caller: {lines:?}"
    );

    // The attachment stays usable after the action's output is drained.
    assert!(!svc.server_version()?.is_empty());
    svc.detach()
}

#[test]
fn expected_db_attaches_for_that_database() -> Result<(), FbError> {
    let db = "test_svc_expected_db.fdb";
    scratch_db(db)?;
    // isc_spb_expected_db is a Firebird 3 item.
    if svc()?.server_version()?.contains("Firebird 2") {
        return Ok(());
    }

    let mut svc = svc_builder().expected_db(db).attach()?;
    let mut lines = 0usize;
    svc.backup_with_output(
        db,
        "test_svc_expected_db.fbk",
        SvcBackupOptions::default(),
        |_| lines += 1,
    )?;
    assert!(lines > 0, "the backup ran without output");
    svc.detach()
}

#[cfg(feature = "pure_rust")]
#[test]
fn pure_rust_can_be_chosen_explicitly() -> Result<(), FbError> {
    let mut svc = ServiceManager::builder()
        .host("localhost")
        .user("SYSDBA")
        .pass("masterkey")
        .pure_rust()
        .attach()?;
    let version = svc.server_version()?;
    assert!(!version.is_empty());
    svc.detach()
}
