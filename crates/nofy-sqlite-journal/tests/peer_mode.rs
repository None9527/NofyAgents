//! Isolate the process-global SQLite logger from the parallel library suite.
//! The managed-peer acceptance test is in lib.rs; this compares raw modes.
use nofy_sqlite_journal::JournalMode;
use rusqlite::Connection;
use std::{io::Write, time::Duration};

fn mode(conn: &Connection) -> String {
    conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn compare_raw_default_and_explicit_truncate_peer_after_wal_conversion() {
    // SAFETY: this integration binary contains one test; this is its first
    // SQLite invocation, and the callback never makes SQLite calls.
    unsafe {
        rusqlite::trace::config_log(Some(|code, message| {
            let _ = writeln!(std::io::stderr(), "sqlite log {code}: {message}");
        }))
        .unwrap();
    }
    let _ = writeln!(std::io::stderr(), "sqlite version: {}", rusqlite::version());
    for configure_peer in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("shared.sqlite");
        {
            let seed = JournalMode::Wal.open_exact(&path).unwrap();
            seed.execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('seed');")
                .unwrap();
        }
        // No follow-up SQL on the owner until after the peer write.
        let owner = JournalMode::Truncate.open_exact(&path).unwrap();
        let peer = Connection::open(&path).unwrap();
        peer.busy_timeout(Duration::ZERO).unwrap();
        if configure_peer {
            peer.pragma_update(None, "journal_mode", "TRUNCATE")
                .unwrap();
        }
        let peer_mode = mode(&peer);
        let seed: String = peer.query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(seed, "seed");
        let write = peer.execute("INSERT INTO t VALUES ('peer')", []);
        let _ = writeln!(
            std::io::stderr(),
            "configured={configure_peer} peer_mode={peer_mode} owner_mode={} write={write:?}",
            mode(&owner)
        );
        drop(peer);
        drop(owner);
        let reopened = Connection::open(&path).unwrap();
        let rows: i64 = reopened
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        let _ = writeln!(
            std::io::stderr(),
            "configured={configure_peer} durable_rows={rows}"
        );
        if configure_peer {
            assert_eq!(peer_mode, "truncate");
            assert_eq!(write.unwrap(), 1);
            assert_eq!(rows, 2);
        } else if write.is_ok() {
            assert_eq!(rows, 2);
        } else {
            // A failed mixed-mode write must not become a committed row.
            assert_eq!(rows, 1);
        }
        // Mixed-mode interoperability is not a supported writer contract.
        // The same-mode managed peer must succeed independently in lib.rs.
    }
}
