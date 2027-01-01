//! Exercise the SQL that can cross the network boundary without a live account.

use super::*;
use crate::db::{Cell, Column, Kind};

#[test]
fn server_reads_reject_writes_locks_and_extra_statements_before_connecting() {
    let stop = Arc::new(AtomicBool::new(true));
    for server in [Server::Postgres, Server::Mysql] {
        let session = Connection(Arc::new(Settings {
            server,
            host: "invalid.invalid".into(),
            port: 0,
            database: "fixture".into(),
            username: Zeroizing::new(String::new()),
            sign_in: SignIn::Typed(Zeroizing::new(String::new())),
        }));
        for sql in [
            "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t; DELETE FROM t",
            "SELECT 1 INTO OUTFILE 'result'",
            "SELECT arbitrary_function(name) FROM t",
            "SELECT 1 /*! INTO OUTFILE 'result' */ + 1",
        ] {
            let error = session.query(sql, 0, &stop).unwrap_err();
            assert_ne!(error.to_string(), "Stopped.", "{sql}");
        }
        let result = session.query("WITH names AS (SELECT 'a;b' AS name) SELECT count(*) FROM names", 0, &stop);
        assert_eq!(result.unwrap_err().to_string(), "Stopped.");
    }
}

#[test]
fn remote_search_keeps_bound_values_separate_and_quotes_both_identifier_dialects() -> Result<()> {
    let table = protocol::Table { schema: "sales".into(), name: "a\"b`c".into(), view: false };
    let column = Column { name: "Item Code".into(), declared: "TEXT".into(), required: false, default: None, key: 0, generated: false };
    let filter = Filter { search: "Parker's 100%_size".into(), sort: Some((0, false)), column: None, equals: vec![(column.name.clone(), Cell { kind: Kind::Text, text: "Billy's".into() })] };
    for server in [Server::Postgres, Server::Mysql] {
        let (sql, bind) = protocol::listing(server, &table, std::slice::from_ref(&column), 64, &filter)?;
        assert_eq!(bind, [filter.search.as_str(), "Billy's"]);
        assert!(!sql.contains("Billy") && !sql.contains("Parker"));
        assert!(sql.ends_with("DESC LIMIT 65 OFFSET 64"));
        if server == Server::Postgres {
            assert!(sql.contains("\"sales\".\"a\"\"b`c\"") && sql.contains("$1") && sql.contains("$2"));
        } else {
            assert!(sql.contains("`sales`.`a\"b``c`") && sql.matches('?').count() == 2);
        }
    }
    Ok(())
}

#[test]
fn a_plaintext_refusal_and_stop_during_a_handshake_close_the_socket_before_sign_in() -> Result<()> {
    use std::{
        io::{ErrorKind, Read, Write},
        net::{Ipv4Addr, TcpListener},
        thread,
        time::Instant,
    };
    for (server, cancel) in [(Server::Postgres, false), (Server::Postgres, true), (Server::Mysql, true)] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let session = Connection(Arc::new(Settings {
            server,
            host: Ipv4Addr::LOCALHOST.to_string(),
            port: listener.local_addr()?.port(),
            database: "sample".into(),
            username: Zeroizing::new("fixture".to_owned()),
            sign_in: SignIn::Typed(Zeroizing::new(String::new())),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let worker = thread::spawn(move || session.query("SELECT 1", 0, &flag));
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == ErrorKind::WouldBlock && !worker.is_finished() && Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    return Err(e.into());
                }
            }
        };
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        socket.set_write_timeout(Some(Duration::from_secs(3)))?;
        if server == Server::Postgres {
            let mut request = [0u8; 8];
            socket.read_exact(&mut request)?;
            assert_eq!(&request, b"\x00\x00\x00\x08\x04\xd2\x16\x2f");
        }
        if cancel {
            stop.store(true, Ordering::Relaxed);
        } else {
            socket.write_all(b"N")?;
        }
        // Neither a PostgreSQL peer refusing TLS nor a silent peer gets
        // startup parameters, including the fixture username and database.
        assert_eq!(socket.read(&mut [0; 1])?, 0);
        let error = worker.join().expect("database worker panicked").unwrap_err().to_string();
        assert_eq!(error == "Stopped.", cancel);
        assert!(!error.contains("fixture") && !error.contains("sample"));
    }
    Ok(())
}
