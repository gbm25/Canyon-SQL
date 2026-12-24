//! `Session`: one connection we keep for several statements, with its own transaction.

use crate::support::test_db::TestDb;
use crate::support::{Backend, db_test};
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseType, DbConnection};
use canyon_sql::runtime::tokio::time::sleep;
use std::time::Duration;

// COUNT(*) is a BIGINT on PostgreSQL and MySQL, and an int on SQL Server
fn count_sql(db: DatabaseType) -> &'static str {
    match Backend::of(db) {
        Backend::Mssql => "SELECT CAST(COUNT(*) AS BIGINT) FROM s",
        _ => "SELECT COUNT(*) FROM s",
    }
}

// The server's id for the session the statement runs on
fn session_id_sql(db: DatabaseType) -> &'static str {
    match Backend::of(db) {
        Backend::Pg => "SELECT pg_catalog.pg_backend_pid()::bigint",
        Backend::Mssql => "SELECT CAST(@@SPID AS BIGINT)",
        Backend::Mysql => "SELECT CAST(CONNECTION_ID() AS SIGNED)",
    }
}

// PostgreSQL and SQL Server: is the server session still there? It's what holds the
// transaction and its locks. On MySQL the pool keeps the connection, so we ask if it
// still has an open InnoDB transaction
fn session_alive_sql(db: DatabaseType) -> &'static str {
    match Backend::of(db) {
        Backend::Pg => "SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE pid::bigint = $1",
        Backend::Mssql => {
            "SELECT CAST(COUNT(*) AS BIGINT) FROM sys.dm_exec_sessions WHERE session_id = @P1"
        }
        Backend::Mysql => {
            "SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id = ?"
        }
    }
}

// The server ends the session a few ms after the connection closes, so we keep asking.
// `false` if it's still there after 2 s
async fn wait_until_gone(db: &TestDb, id: i64) -> CanyonResult<bool> {
    let sql = session_alive_sql(db.db_type());
    for _ in 0..100 {
        if db.conn().query_one_for::<i64>(sql, &[&id]).await? == 0 {
            return Ok(true);
        }
        sleep(Duration::from_millis(20)).await;
    }
    Ok(false)
}

async fn create_table(db: &TestDb) -> CanyonResult<()> {
    db.conn().execute("CREATE TABLE s (c INT)", &[]).await?;
    Ok(())
}

db_test!(rollback_undoes_writes, async |db| {
    create_table(db).await?;
    let count = count_sql(db.db_type());
    let session = db.conn().acquire().await?;
    let transactional_ddl = db.backend() != Backend::Mysql;
    assert_eq!(session.transactional_ddl(), transactional_ddl);
    session.begin().await?;
    session.execute("INSERT INTO s (c) VALUES (1)", &[]).await?;
    assert_eq!(
        session.query_one_for::<i64>(count, &[]).await?,
        1,
        "the session sees its own write"
    );
    session.rollback().await?;
    assert_eq!(session.query_one_for::<i64>(count, &[]).await?, 0);
    session.release().await?;
    // Inserts roll back on MySQL too, only DDL commits on its own there
    assert_eq!(db.conn().query_one_for::<i64>(count, &[]).await?, 0);
    Ok(())
});

db_test!(commit_keeps_writes, async |db| {
    create_table(db).await?;
    let session = db.conn().acquire().await?;
    session.begin().await?;
    session.execute("INSERT INTO s (c) VALUES (1)", &[]).await?;
    session.commit().await?;
    session.release().await?;
    let after = db
        .conn()
        .query_one_for::<i64>(count_sql(db.db_type()), &[])
        .await?;
    assert_eq!(after, 1);
    Ok(())
});

db_test!(release_rolls_back_and_closes, async |db| {
    create_table(db).await?;
    let session = db.conn().acquire().await?;
    let id = session
        .query_one_for::<i64>(session_id_sql(db.db_type()), &[])
        .await?;
    session.begin().await?;
    session.execute("INSERT INTO s (c) VALUES (1)", &[]).await?;
    session.release().await?; // no commit: must roll back
    assert!(wait_until_gone(db, id).await?, "session {id} still open");
    let after = db
        .conn()
        .query_one_for::<i64>(count_sql(db.db_type()), &[])
        .await?;
    assert_eq!(after, 0);
    Ok(())
});

db_test!(dropped_session_leaves_nothing, async |db| {
    create_table(db).await?;
    let session = db.conn().acquire().await?;
    let id = session
        .query_one_for::<i64>(session_id_sql(db.db_type()), &[])
        .await?;
    session.begin().await?;
    session.execute("INSERT INTO s (c) VALUES (1)", &[]).await?;
    // A run that is cancelled or panics drops the session without calling `release`
    drop(session);
    assert!(wait_until_gone(db, id).await?, "session {id} still open");
    let after = db
        .conn()
        .query_one_for::<i64>(count_sql(db.db_type()), &[])
        .await?;
    assert_eq!(after, 0);
    Ok(())
});
