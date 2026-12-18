//!
//! Rust Firebird Client
//!
//! Connection tests
//!

mk_tests_default! {
    #[allow(unused_imports)]
    use crate::*;
    use std::time::SystemTime;

    #[cfg(all(feature = "embedded_tests", not(feature = "pure_rust")))]
    #[test]
    fn local_engine_only_opens_the_database_without_a_network_provider() -> Result<(), FbError> {
        let mut builder = cbuilder();
        if let Ok(path) = std::env::var("RSFBCLIENT_EMBEDDED_TEST_DB") {
            builder.db_name(path);
        }
        let mut conn = builder.local_engine_only().connect()?;
        let (protocol,): (Option<String>,) = conn.query_first(
            "SELECT RDB$GET_CONTEXT('SYSTEM', 'NETWORK_PROTOCOL') FROM RDB$DATABASE", (),
        )?.unwrap();
        assert!(protocol.is_none());
        conn.close()
    }

    #[cfg(feature = "pure_rust")]
    #[test]
    fn wire_crypt_uses_the_strongest_plugin_offered() -> Result<(), FbError> {
        let mut conn: crate::SimpleConnection = cbuilder().connect()?.into();
        if conn.server_engine()? < EngineVersion::V4 {
            return Ok(());
        }

        let (encrypted, plugin, version): (bool, String, String) = conn
            .query_first(
                "SELECT MON$WIRE_ENCRYPTED, TRIM(MON$WIRE_CRYPT_PLUGIN), \
                        RDB$GET_CONTEXT('SYSTEM', 'ENGINE_VERSION') FROM MON$ATTACHMENTS \
                 WHERE MON$ATTACHMENT_ID = CURRENT_CONNECTION",
                (),
            )?
            .unwrap();
        assert!(encrypted);
        // Firebird 4.0.0 offers ChaCha and Arc4. ChaCha64 was added in 4.0.1.
        let expected = if version == "4.0.0" { "ChaCha" } else { "ChaCha64" };
        assert_eq!(expected, plugin);

        // The ciphers stay in step over a large exchange in both directions.
        let big = "x".repeat(8_000);
        let (back,): (String,) = conn
            .query_first("SELECT CAST(? AS VARCHAR(8000)) FROM RDB$DATABASE", (big.clone(),))?
            .unwrap();
        assert_eq!(big, back);

        Ok(())
    }

    #[test]
    fn attachment_info_preserves_the_active_transaction() -> Result<(), FbError> {
        let mut conn: crate::SimpleConnection = cbuilder().connect()?.into();
        let version = conn.server_engine()?;
        conn.begin_transaction()?;
        let sql = "SELECT CURRENT_TRANSACTION FROM RDB$DATABASE";
        let transaction: Option<(i64,)> = conn.query_first(sql, ())?;
        assert!(transaction.is_some());

        conn.probe_attachment()?;
        assert!(conn.limbo_ids()?.is_empty());
        if version >= EngineVersion::V5 {
            let before = conn.database_identity()?;
            let mut other: crate::SimpleConnection = cbuilder().connect()?.into();
            assert_eq!(other.database_identity()?, before);
        }
        assert_eq!(conn.query_first(sql, ())?, transaction);
        conn.rollback()
    }

    #[test]
    fn borrowed_simple_connection_preserves_attachment_and_transaction() -> Result<(), FbError> {
        let mut conn: crate::SimpleConnection = cbuilder().connect()?.into();
        conn.begin_transaction()?;
        let sql = "SELECT CURRENT_CONNECTION, CURRENT_TRANSACTION FROM RDB$DATABASE";
        let before: (i64, i64) = conn.query_first(sql, ())?.unwrap();
        let mut matching = 0;
        #[cfg(feature = "linking")]
        {
            matching += usize::from(conn.as_native_dyn_link().is_some());
            if let Some(typed) = conn.as_native_dyn_link_mut() {
                assert_eq!(typed.query_first::<_, (i64, i64)>(sql, ())?, Some(before));
            }
        }
        #[cfg(feature = "dynamic_loading")]
        {
            matching += usize::from(conn.as_native_dyn_load().is_some());
            if let Some(typed) = conn.as_native_dyn_load_mut() {
                assert_eq!(typed.query_first::<_, (i64, i64)>(sql, ())?, Some(before));
            }
        }
        #[cfg(feature = "pure_rust")]
        {
            matching += usize::from(conn.as_pure_rust().is_some());
            if let Some(typed) = conn.as_pure_rust_mut() {
                assert_eq!(typed.query_first::<_, (i64, i64)>(sql, ())?, Some(before));
            }
        }
        assert_eq!(matching, 1);
        assert_eq!(conn.query_first::<_, (i64, i64)>(sql, ())?, Some(before));
        conn.rollback()?;
        Ok(())
    }

    #[test]
    #[cfg(all(feature = "linking", not(feature = "embedded_tests"), not(feature = "pure_rust")))]
    fn string_conn1() -> Result<(), FbError> {
        builder_native()
            .from_string(
                "firebird://SYSDBA:masterkey@localhost:3050/test.fdb?dialect=3",
            )?
            .connect()?;

        builder_native()
            .from_string(
                "firebird://localhost:3050/test.fdb",
            )?
            .connect()?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "dynamic_loading", not(feature = "embedded_tests"), not(feature = "pure_rust")))]
    fn string_conn2() -> Result<(), FbError> {

        #[cfg(target_os = "linux")]
        let libfbclient = "libfbclient.so";
        #[cfg(target_os = "windows")]
        let libfbclient = "fbclient.dll";
        #[cfg(target_os = "macos")]
        let libfbclient = "libfbclient.dylib";

        builder_native()
            .from_string(
                &format!("firebird://SYSDBA:masterkey@localhost:3050/test.fdb?dialect=3&lib={}", libfbclient),
            )?
            .connect()?;

        builder_native()
            .from_string(
                &format!("firebird://localhost:3050/test.fdb?lib={}", libfbclient),
            )?
            .connect()?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "linking", feature = "embedded_tests", not(feature = "dynamic_loading"), not(feature = "pure_rust")))]
    fn string_conn3() -> Result<(), FbError> {
        builder_native()
            .from_string(
                "firebird:///tmp/embedded_tests.fdb?dialect=3",
            )?
            .connect()?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "dynamic_loading", feature = "embedded_tests", not(feature = "linking"), not(feature = "pure_rust")))]
    fn string_conn4() -> Result<(), FbError> {

        #[cfg(target_os = "linux")]
        let libfbclient = "libfbclient.so";
        #[cfg(target_os = "windows")]
        let libfbclient = "fbclient.dll";
        #[cfg(target_os = "macos")]
        let libfbclient = "libfbclient.dylib";

        builder_native()
            .from_string(
                &format!("firebird:///tmp/embedded_tests.fdb?dialect=3&lib={}", libfbclient),
            )?
            .connect()?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "pure_rust", not(feature = "native_client")))]
    fn string_conn5() -> Result<(), FbError> {
        builder_pure_rust()
            .from_string(
                "firebird://SYSDBA:masterkey@localhost:3050/test.fdb?dialect=3",
            )?
            .connect()?;

        builder_pure_rust()
            .from_string(
                "firebird://localhost:3050/test.fdb",
            )?
            .connect()?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "linking", not(feature = "embedded_tests")))]
    fn roles_from_string_conn() -> Result<(), FbError> {

        let mut conn = cbuilder()
            .connect()?;

        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        conn.execute(&format!("create user role_str_con{} password '123'", epoch), ())?;

        conn.execute("drop role app;", ()).ok();
        conn.execute("create role app;", ())?;

        conn.execute("drop table sale;", ()).ok();
        conn.execute("create table sale (id int);", ())?;

        conn.execute("revoke all on sale from public;", ())?;
        conn.execute("grant all on sale to app;", ())?;
        conn.execute(&format!("grant app to user role_str_con{};", epoch), ())?;

        conn.close()?;

        let mut uconn = builder_native()
            .from_string(
                &format!("firebird://role_str_con{}:123@localhost:3050/test.fdb", epoch),
            )?
            .connect()?;
        assert!(uconn.execute("insert into sale (id) values (?)", (1,)).is_err());
        uconn.close()?;

        let mut uconn = builder_native()
            .from_string(
                &format!("firebird://role_str_con{}:123@localhost:3050/test.fdb?role_name=app", epoch),
            )?
            .connect()?;

        uconn.execute("insert into sale (id) values (?)", (1,))?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "linking", not(feature = "embedded_tests")))]
    fn roles_from_conn_builder() -> Result<(), FbError> {

        let mut conn = cbuilder()
            .connect()?;

        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        conn.execute(&format!("create user role_cb{} password '123'", epoch), ())?;

        conn.execute("drop role app2;", ()).ok();
        conn.execute("create role app2;", ())?;

        conn.execute("drop table sale;", ()).ok();
        conn.execute("create table sale (id int);", ())?;

        conn.execute("revoke all on sale from public;", ())?;
        conn.execute("grant all on sale to app2;", ())?;
        conn.execute(&format!("grant app2 to user role_cb{};", epoch), ())?;

        conn.close()?;

        let mut uconn = builder_native()
            .with_dyn_link()
            .with_remote()
            .user(format!("role_cb{}", epoch))
            .pass("123")
            .connect()?;
        assert!(uconn.execute("insert into sale (id) values (?)", (1,)).is_err());
        uconn.close()?;

        let mut uconn = builder_native()
            .with_dyn_link()
            .with_remote()
            .user(format!("role_cb{}", epoch))
            .pass("123")
            .role("app2")
            .connect()?;

        uconn.execute("insert into sale (id) values (?)", (1,))?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "pure_rust", not(feature = "native_client")))]
    fn pure_roles_from_string_conn() -> Result<(), FbError> {

        let mut conn = cbuilder()
            .connect()?;

        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        conn.execute(&format!("create user pu_role_scon{} password '123'", epoch), ())?;

        conn.execute("drop role app;", ()).ok();
        conn.execute("create role app;", ())?;

        conn.execute("drop table sale;", ()).ok();
        conn.execute("create table sale (id int);", ())?;

        let _ = conn.execute("revoke all on sale from public;", ());
        conn.execute("grant all on sale to app;", ())?;
        conn.execute(&format!("grant app to user pu_role_scon{};", epoch), ())?;

        conn.close()?;

        let mut uconn = builder_pure_rust()
            .from_string(
                &format!("firebird://PU_ROLE_SCON{}:123@localhost:3050/test.fdb", epoch),
            )?
            .connect()?;
        assert!(uconn.execute("insert into sale (id) values (?)", (1,)).is_err());
        uconn.close()?;

        let mut uconn = builder_pure_rust()
            .from_string(
                &format!("firebird://PU_ROLE_SCON{}:123@localhost:3050/test.fdb?role_name=app", epoch),
            )?
            .connect()?;

        uconn.execute("insert into sale (id) values (?)", (1,))?;

        Ok(())
    }

    #[test]
    #[cfg(all(feature = "pure_rust", not(feature = "native_client")))]
    fn pure_roles_from_cbuilder() -> Result<(), FbError> {

        let mut conn = cbuilder()
            .connect()?;

        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        conn.execute(&format!("create user pu_role_cb{} password '123'", epoch), ())?;

        conn.execute("drop role app2;", ()).ok();
        conn.execute("create role app2;", ())?;

        conn.execute("drop table sale;", ()).ok();
        conn.execute("create table sale (id int);", ())?;

        let _ = conn.execute("revoke all on sale from public;", ());
        conn.execute("grant all on sale to app2;", ())?;
        conn.execute(&format!("grant app2 to user pu_role_cb{};", epoch), ())?;

        conn.close()?;

        let mut uconn = builder_pure_rust()
            .user(format!("PU_ROLE_CB{}", epoch))
            .pass("123")
            .connect()?;
        assert!(uconn.execute("insert into sale (id) values (?)", (1,)).is_err());
        uconn.close()?;

        let mut uconn = builder_pure_rust()
            .user(format!("PU_ROLE_CB{}", epoch))
            .pass("123")
            .role("app2")
            .connect()?;

        uconn.execute("insert into sale (id) values (?)", (1,))?;

        Ok(())
    }

    #[test]
    #[cfg(all(not(feature = "embedded_tests")))]
    fn new_user_conn() -> Result<(), FbError> {

        let mut conn = cbuilder()
            .connect()?;

        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        conn.execute(&format!("create user NEW{} password '123'", epoch), ())?;

        conn.close()?;

        let conn2 = cbuilder()
            .user(format!("NEW{}", epoch))
            .pass("123")
            .connect()?;
        conn2.close()?;

        Ok(())
    }

    #[test]
    #[cfg(all(not(feature = "embedded_tests")))]
    fn no_db_triggers() -> Result<(), FbError> {

        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let mut conn = cbuilder()
            .connect()?;

        conn.execute(&format!("create table log_conn{} (id int);", epoch), ())?;

        conn.execute(&format!("create trigger trig_conexao{0} on connect as begin  insert into log_conn{0} (id) values (5); end", epoch), ())?;

        conn.close()?;

        let mut conn2 = cbuilder()
            .no_db_triggers()
            .connect()?;

        let resp: Option<(i32,)> = conn2.query_first(&format!("select * from log_conn{}", epoch), ())?;
        assert_eq!(None, resp);

        conn2.close()?;

        let mut conn3 = cbuilder()
            .connect()?;

        let resp: Option<(i32,)> = conn3.query_first(&format!("select * from log_conn{}", epoch), ())?;
        assert_eq!(Some((5,)), resp);

        conn3.execute(&format!("drop trigger trig_conexao{};", epoch), ()).ok();
        conn3.execute(&format!("drop table log_conn{};", epoch), ()).ok();
        conn3.close()?;

        Ok(())
    }
}

#[cfg(feature = "pure_rust")]
#[test]
fn explicit_close_releases_the_wire_socket() -> Result<(), crate::FbError> {
    use std::io;
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::time::Duration;

    // The forwarding socket stays open after the server detaches. Only the
    // driver's drop can produce EOF on the client-to-server stream.
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let upstream = TcpStream::connect(("127.0.0.1", 3050))?;

    std::thread::scope(|scope| {
        let proxy = scope.spawn(move || -> io::Result<()> {
            let (mut client, _) = listener.accept()?;
            client.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut replies = upstream.try_clone()?;
            let mut downstream = client.try_clone()?;
            let reply_task = scope.spawn(move || io::copy(&mut replies, &mut downstream));
            let result = io::copy(&mut client, &mut &upstream);
            upstream.shutdown(Shutdown::Both)?;
            // A server may tear down its transport already after detach.
            let _ = reply_task.join().unwrap();
            result.map(|_| ())
        });

        crate::builder_pure_rust()
            .host("127.0.0.1")
            .port(port)
            .connect()?
            .close()?;
        proxy.join().unwrap()?;
        Ok(())
    })
}
