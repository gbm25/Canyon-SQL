//! Migrations run by a login with fewer rights than the test's own: what each database
//! lets that login see and do, and what the plan and the run make of it. Every test
//! makes its logins (and roles) with [`as_login`], which drops them after, also when
//! the test fails.

use super::engine::texts;
use super::introspection::read;
use super::runner::{id, q};
use super::uniques::{
    Backend, T0, applies_on, backend, canyon_rows, decisions, exec, other_schema, owned, plan_on,
    refused, refuses_on, run_on, shown, t0,
};
use crate::support::test_db::{
    TestDb, db_name, is_mysql_test_user, is_safe_name, now_secs, random_suffix,
};
use crate::support::{db_test, db_test_on};
use canyon_migrations::planning::{Conflict, NotRestorable};
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseConnector, DbConnection};
use canyon_sql::migrations::MigrationError;
use std::error::Error;
use std::panic::AssertUnwindSafe;

/// The password of every login these tests make.
const PASSWORD: &str = "Canyon-test-pass-1";

/// A login (or role) name for this test's server, tagged `tag`: like a test database's
/// name, so the stale sweep finds it. MySQL names take 32 characters at most, so there
/// it's `cna_<hex>`, the shape the sweep looks for.
fn principal(db: &TestDb, tag: &str) -> String {
    let name = match backend(db) {
        Backend::Mysql => format!("cna_{:08x}", random_suffix()),
        _ => db_name(tag, now_secs(), random_suffix()),
    };
    let swept = match backend(db) {
        Backend::Mysql => is_mysql_test_user(&name),
        _ => is_safe_name(&name),
    };
    assert!(swept, "not a test login name: {name}");
    name
}

/// A MySQL role, made as a locked account: Canyon sends every statement as a prepared
/// one, and `CREATE ROLE`, `DROP ROLE` and `SET DEFAULT ROLE` aren't preparable (1295).
/// MySQL grants any account as a role; this one can't log in. The password is only
/// there so `password_last_changed` gives the stale sweep its creation time.
fn mysql_role(role: &str) -> String {
    format!("CREATE USER '{role}'@'%' IDENTIFIED BY '{PASSWORD}' ACCOUNT LOCK")
}

/// A login to make, the statements that give it its rights (run in order by the test's
/// own login), and the ones that take them away and drop it (all run, also after a
/// failed setup).
struct Grants {
    user: String,
    setup: Vec<String>,
    teardown: Vec<String>,
}

impl Grants {
    /// Every right on the test's database (PostgreSQL: on `public`, and owner of `t0`)
    /// and none on `s1`: a login that can't see `s1`'s tables on SQL Server and MySQL.
    fn own_database_only(db: &TestDb) -> Self {
        let user = principal(db, "login");
        let p = PASSWORD;
        let (setup, teardown) = match backend(db) {
            Backend::Pg => (
                vec![
                    format!("CREATE ROLE \"{user}\" LOGIN PASSWORD '{p}'"),
                    format!("GRANT ALL ON SCHEMA public TO \"{user}\""),
                    format!("ALTER TABLE t0 OWNER TO \"{user}\""),
                ],
                // `t0` goes back to the test's login: dropping it would hit `s1.t1`'s key
                vec![
                    format!("REASSIGN OWNED BY \"{user}\" TO CURRENT_USER"),
                    format!("DROP OWNED BY \"{user}\""),
                    format!("DROP ROLE \"{user}\""),
                ],
            ),
            Backend::Mssql => (
                vec![
                    format!("CREATE LOGIN [{user}] WITH PASSWORD = '{p}', CHECK_POLICY = OFF"),
                    format!("CREATE USER [{user}] FOR LOGIN [{user}]"),
                    format!(
                        "GRANT ALTER, SELECT, INSERT, UPDATE, DELETE, REFERENCES, VIEW DEFINITION \
                         ON SCHEMA::dbo TO [{user}]"
                    ),
                    format!("GRANT CREATE TABLE TO [{user}]"),
                ],
                vec![
                    format!("DROP USER [{user}]"),
                    format!(
                        "DECLARE @k nvarchar(max) = N''; \
                         SELECT @k = @k + N'BEGIN TRY KILL ' + CAST(session_id AS nvarchar(10)) \
                         + N' END TRY BEGIN CATCH IF ERROR_NUMBER() <> 6106 THROW; END CATCH;' \
                         FROM sys.dm_exec_sessions WHERE login_name = N'{user}'; EXEC (@k)"
                    ),
                    format!("DROP LOGIN [{user}]"),
                ],
            ),
            Backend::Mysql => (
                vec![
                    format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{p}'"),
                    format!("GRANT ALL ON `{}`.* TO '{user}'@'%'", db.name()),
                ],
                vec![format!("DROP USER '{user}'@'%'")],
            ),
        };
        Self {
            user,
            setup,
            teardown,
        }
    }

    /// [`Self::own_database_only`], plus what lets the login see `s1.t1` but not alter
    /// it (PostgreSQL: USAGE on `s1`; SQL Server: VIEW DEFINITION on `s1`; MySQL: SELECT
    /// on `s1.t1`).
    fn no_alter(db: &TestDb, s1: &str) -> Self {
        let mut grants = Self::own_database_only(db);
        let user = &grants.user;
        let see = match backend(db) {
            Backend::Pg => format!("GRANT USAGE ON SCHEMA {s1} TO \"{user}\""),
            Backend::Mssql => format!("GRANT VIEW DEFINITION ON SCHEMA::{s1} TO [{user}]"),
            Backend::Mysql => format!("GRANT SELECT ON `{s1}`.t1 TO '{user}'@'%'"),
        };
        grants.setup.push(see);
        grants
    }

    /// [`Self::own_database_only`], plus a role with every right on `s1` (PostgreSQL:
    /// owner of `s1.t1`, USAGE on `s1`; SQL Server: ALTER and VIEW DEFINITION on `s1`;
    /// MySQL: ALL on `s1`, the login's default role), the login in it.
    fn s1_through_role(db: &TestDb, s1: &str) -> Self {
        let mut grants = Self::own_database_only(db);
        let user = grants.user.clone();
        let role = principal(db, "role");
        let (setup, teardown): (Vec<String>, Vec<String>) = match backend(db) {
            Backend::Pg => (
                vec![
                    format!("CREATE ROLE \"{role}\" NOLOGIN"),
                    format!("GRANT USAGE ON SCHEMA {s1} TO \"{role}\""),
                    format!("ALTER TABLE {s1}.t1 OWNER TO \"{role}\""),
                    format!("GRANT \"{role}\" TO \"{user}\""),
                ],
                vec![
                    format!("REASSIGN OWNED BY \"{role}\" TO CURRENT_USER"),
                    format!("DROP OWNED BY \"{role}\""),
                    format!("DROP ROLE \"{role}\""),
                ],
            ),
            // A database role: it goes with the test's database too
            Backend::Mssql => (
                vec![
                    format!("CREATE ROLE [{role}]"),
                    format!("GRANT ALTER, VIEW DEFINITION ON SCHEMA::{s1} TO [{role}]"),
                    format!("ALTER ROLE [{role}] ADD MEMBER [{user}]"),
                ],
                vec![format!("DROP ROLE [{role}]")],
            ),
            Backend::Mysql => (
                vec![
                    mysql_role(&role),
                    format!("GRANT ALL ON `{s1}`.* TO '{role}'@'%'"),
                    format!("GRANT '{role}'@'%' TO '{user}'@'%'"),
                    format!("ALTER USER '{user}'@'%' DEFAULT ROLE '{role}'@'%'"),
                ],
                vec![format!("DROP USER '{role}'@'%'")],
            ),
        };
        grants.setup.extend(setup);
        // The role after the login: PostgreSQL drops the login's grants first, SQL
        // Server a role with members
        grants.teardown.extend(teardown);
        grants
    }

    /// MySQL: a login with no right of its own, whose role has ALL on the test's
    /// database (its default role).
    #[cfg(feature = "mysql")]
    fn own_database_through_role(db: &TestDb) -> Self {
        let user = principal(db, "login");
        let role = principal(db, "role");
        let p = PASSWORD;
        Self {
            setup: vec![
                format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{p}'"),
                mysql_role(&role),
                format!("GRANT ALL ON `{}`.* TO '{role}'@'%'", db.name()),
                format!("GRANT '{role}'@'%' TO '{user}'@'%'"),
                format!("ALTER USER '{user}'@'%' DEFAULT ROLE '{role}'@'%'"),
            ],
            teardown: vec![
                format!("DROP USER '{user}'@'%'"),
                format!("DROP USER '{role}'@'%'"),
            ],
            user,
        }
    }

    /// Adds a statement to the setup, after the others.
    #[cfg(feature = "mysql")]
    fn and(mut self, sql: impl FnOnce(&str) -> String) -> Self {
        let sql = sql(&self.user);
        self.setup.push(sql);
        self
    }
}

/// Makes the login `grants` describes, runs `body` connected to the test's database as
/// it, and runs the teardown after, also when `body` fails or panics. Dropping this
/// future before it ends skips the teardown and leaves the logins to `sweep_stale`.
async fn as_login(
    db: &TestDb,
    grants: &Grants,
    body: impl AsyncFnOnce(&DatabaseConnector) -> CanyonResult<()>,
) -> CanyonResult<()> {
    use canyon_sql::runtime::futures::FutureExt;
    let made = async {
        for sql in &grants.setup {
            db.conn().execute(sql, &[]).await?;
        }
        Ok::<_, canyon_sql::CanyonError>(())
    }
    .await;
    let outcome = match made {
        Ok(()) => {
            AssertUnwindSafe(async {
                let conn = db.connect_as(&grants.user, PASSWORD).await?;
                body(&conn).await
            })
            .catch_unwind()
            .await
        }
        Err(e) => Ok(Err(e)),
    };
    // Best effort, every statement: a failed setup leaves part of it
    let mut cleanup = Ok(());
    for sql in &grants.teardown {
        if let Err(e) = db.conn().execute(sql, &[]).await {
            eprintln!("`{sql}` failed: {e}");
            cleanup = Err(e);
        }
    }
    match outcome {
        Ok(result) => result.and(cleanup),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The names of the foreign keys of `table`, as the test's own login reads them.
async fn fk_names(db: &TestDb, table: &str) -> Vec<String> {
    let model = read(db, &[]).await.model;
    let Some(t) = model.table(&q(table)) else {
        return Vec::new();
    };
    (t.foreign_keys.iter())
        .filter_map(|fk| fk.name.as_ref().map(ToString::to_string))
        .collect()
}

/// The database's error code is in `err`'s text, as the drivers print it (SQL Server
/// `(code: N,`, MySQL `(N)`).
fn has_code(err: &(dyn Error + 'static), code: u32) -> bool {
    let text = canyon_sql::core::error_chain(err);
    text.contains(&format!("(code: {code},")) || text.contains(&format!("({code})"))
}

// ---- a foreign key on a table the login can't see

/// `t0 (id_old INT PK, c0)` and `s1.t1 (id, r → t0 (id_old))`, the key named `t1_r_fkey`,
/// plus a UNIQUE on `id_old` when `unique`. Returns `s1`.
async fn fk_from_s1(db: &TestDb, unique: bool) -> CanyonResult<String> {
    let s1 = db.schema("s1");
    let (create_schema, parent) = other_schema(db, &s1);
    let child = format!(
        "CREATE TABLE {s1}.t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
         CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES {parent} (id_old))"
    );
    let hand = "ALTER TABLE t0 ADD CONSTRAINT t0_id_old_hand UNIQUE (id_old)";
    let hand: &[&str] = if unique { &[hand] } else { &[] };
    exec(db, &[T0]).await?;
    // The UNIQUE before the key: SQL Server binds a foreign key to an index when it's made
    exec(db, hand).await?;
    exec(db, &[&create_schema, &child]).await.map(|()| s1)
}

/// The key of `t1` still holds: a row of `t1` needs its `t0` row (with a value for
/// `t0.id` when the run left that column).
async fn key_holds(db: &TestDb, t1: &str) -> CanyonResult<()> {
    let model = read(db, &[]).await.model;
    let with_id = (model.table(&q("t0"))).is_some_and(|t| t.column("id").is_some());
    let row = if with_id {
        "INSERT INTO t0 (id, id_old) VALUES (1, 5)"
    } else {
        "INSERT INTO t0 (id_old) VALUES (5)"
    };
    exec(db, &[row]).await?;
    exec(db, &[&format!("INSERT INTO {t1} (id, r) VALUES (1, 5)")]).await?;
    refused(db, &format!("INSERT INTO {t1} (id, r) VALUES (2, 9)")).await;
    Ok(())
}

// A UNIQUE keeps `id_old` a key, so moving the primary key cycles `s1.t1`'s key when it's
// seen. PostgreSQL shows it to any login and the plan stops; SQL Server and MySQL hide
// it and the plan doesn't touch it. The key still holds after the run: MySQL uses the
// UNIQUE's index for it once the primary key is gone, and SQL Server bound it to the
// UNIQUE when it was made (`fk_from_s1` makes the UNIQUE first)
db_test!(an_fk_the_login_cant_see_with_a_unique_left, async |db| {
    let s1 = fk_from_s1(db, true).await?;
    let t1 = format!("{s1}.t1");
    let d = decisions(true);
    as_login(
        db,
        &Grants::own_database_only(db),
        async |conn| match backend(db) {
            // The catalogs show the key, `has_schema_privilege(s1, 'USAGE')` is false
            Backend::Pg => {
                let no_alter = Conflict::ForeignKeyNotRestorable {
                    table: q(&t1),
                    name: id("t1_r_fkey"),
                    reason: NotRestorable::NoAlter,
                };
                refuses_on(conn, db, &[t0(true)], &d, &[no_alter]).await
            }
            Backend::Mssql | Backend::Mysql => {
                let want = [
                    "4 add column t0.id (bigint)",
                    "6 drop primary key of t0",
                    "8 add primary key to t0 (id)",
                ];
                applies_on(conn, db, &[t0(true)], &d, &want)
                    .await
                    .map(|_| ())
            }
        },
    )
    .await?;
    assert_eq!(fk_names(db, &t1).await, ["t1_r_fkey"], "the key is there");
    key_holds(db, &t1).await
});

// Without the UNIQUE, the key of `s1.t1` needs t0's primary key. PostgreSQL sees it and
// the plan stops; SQL Server and MySQL don't, and the run fails on the primary key
db_test!(an_fk_the_login_cant_see_on_the_key_that_goes, async |db| {
    let s1 = fk_from_s1(db, false).await?;
    let t1 = format!("{s1}.t1");
    let d = decisions(true);
    let before = read(db, &[]).await;
    let rows_before = canyon_rows(db, &before).await?;
    as_login(db, &Grants::own_database_only(db), async |conn| {
        if backend(db) == Backend::Pg {
            let referenced = Conflict::KeyReferenced {
                table: q("t0"),
                columns: vec![id("id_old")],
                referenced_by: q(&t1),
            };
            return refuses_on(conn, db, &[t0(true)], &d, &[referenced]).await;
        }
        let planned = plan_on(conn, db, &[t0(true)], &d).await?;
        let want = [
            "4 add column t0.id (bigint)",
            "6 drop primary key of t0",
            "8 add primary key to t0 (id)",
        ];
        assert_eq!(
            planned.map(|ops| shown(&ops)),
            Ok(owned(&want)),
            "planned ops"
        );
        let err = run_on(conn, &[t0(true)], &d)
            .await
            .expect_err("the primary key is in use");
        let MigrationError::Apply {
            op,
            transactional,
            rolled_back,
            ..
        } = &err
        else {
            panic!("not an apply error: {err}");
        };
        assert_eq!(op, "drop primary key of t0");
        match backend(db) {
            // 3725: the constraint is referenced. Everything is rolled back
            Backend::Mssql => {
                assert!(has_code(&err, 3725), "{err}");
                assert!(*transactional && *rolled_back, "{err}");
            }
            // 1553: the index is needed in a foreign key
            Backend::Mysql => {
                assert!(has_code(&err, 1553), "{err}");
                assert!(!transactional, "{err}");
            }
            Backend::Pg => unreachable!("PostgreSQL stops at the plan"),
        }
        Ok(())
    })
    .await?;
    let after = read(db, &[]).await;
    if backend(db) == Backend::Mysql {
        // Today's behaviour, roadmap P17: MySQL can't undo DDL, so what ran before the
        // failure stays. Here that's `t0.id` and Canyon's own tables; no key was dropped,
        // since Canyon saw none. A fix for P17 that stops before running changes this
        let t0_now = after.model.table(&q("t0")).expect("t0");
        assert!(t0_now.column("id").is_some(), "t0.id stays added");
        let pk = t0_now.primary_key.as_ref().map(|k| k.columns.clone());
        assert_eq!(pk, Some(vec![id("id_old")]), "the primary key didn't move");
        assert_eq!(
            after.canyon_tables,
            ["canyon_migration_history", "canyon_schema_snapshot"]
        );
        let history = texts(
            db,
            "SELECT CONCAT(op, ': ', status) FROM canyon_migration_history ORDER BY id",
        )
        .await?;
        let ran = [
            "create table canyon_schema_snapshot: ok",
            "create table canyon_migration_history: ok",
            "add column t0.id (bigint): ok",
            "drop primary key of t0: failed",
        ];
        let ran: Vec<Option<String>> = ran.iter().map(|r| Some((*r).to_owned())).collect();
        assert_eq!(history, ran, "the history says what ran");
    } else {
        assert_eq!(after.model, before.model, "nothing applied");
        assert_eq!(
            after.canyon_tables, before.canyon_tables,
            "no Canyon tables"
        );
        assert_eq!(canyon_rows(db, &after).await?, rows_before, "no rows");
    }
    assert_eq!(fk_names(db, &t1).await, ["t1_r_fkey"], "the key is there");
    key_holds(db, &t1).await
});

// ---- a foreign key on a table the login sees but may not alter

db_test!(no_right_to_alter_an_fk_in_another_schema, async |db| {
    let s1 = fk_from_s1(db, true).await?;
    let t1 = q(&format!("{s1}.t1"));
    let d = decisions(true);
    // The database's own login may: the plan cycles the key
    let ops = plan_on(db.conn(), db, &[t0(true)], &d).await?;
    assert!(ops.is_ok(), "{ops:?}");
    as_login(db, &Grants::no_alter(db, &s1), async |conn| {
        let no_alter = Conflict::ForeignKeyNotRestorable {
            table: t1.clone(),
            name: id("t1_r_fkey"),
            reason: NotRestorable::NoAlter,
        };
        refuses_on(conn, db, &[t0(true)], &d, &[no_alter]).await
    })
    .await
});

// ---- rights through a role

// PostgreSQL: the login is in the role that owns `s1.t1` (`pg_has_role` is true). SQL
// Server: in a database role with ALTER and VIEW DEFINITION on `s1` (`HAS_PERMS_BY_NAME`
// is 1). Both cycle the key and apply. MySQL: the role's rights on the other database
// don't show in the privilege views, so the plan stops on a run that would work (#75)
db_test!(rights_on_another_schema_through_a_role, async |db| {
    let s1 = fk_from_s1(db, true).await?;
    let t1 = format!("{s1}.t1");
    let d = decisions(true);
    as_login(db, &Grants::s1_through_role(db, &s1), async |conn| {
        if backend(db) == Backend::Mysql {
            let no_alter = Conflict::ForeignKeyNotRestorable {
                table: q(&t1),
                name: id("t1_r_fkey"),
                reason: NotRestorable::NoAlter,
            };
            return refuses_on(conn, db, &[t0(true)], &d, &[no_alter]).await;
        }
        let want = [
            &format!("1 drop foreign key t1_r_fkey of {t1}"),
            "4 add column t0.id (bigint)",
            "6 drop primary key of t0",
            "8 add primary key to t0 (id)",
            &format!("11 add foreign key {t1} (r) to t0"),
        ];
        applies_on(conn, db, &[t0(true)], &d, &want)
            .await
            .map(|_| ())
    })
    .await?;
    assert_eq!(fk_names(db, &t1).await, ["t1_r_fkey"], "same name");
    key_holds(db, &t1).await
});

// MySQL: every right on the app's own database comes through the login's default role.
// A table there without an entity isn't checked (#75): its key is cycled and the run
// applies
db_test_on!(
    mysql_own_database_rights_through_a_role,
    "mysql",
    crate::constants::MYSQL_DS,
    async |db| {
        exec(
            db,
            &[
                T0,
                "ALTER TABLE t0 ADD CONSTRAINT t0_id_old_hand UNIQUE (id_old)",
                "CREATE TABLE t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
             CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
            ],
        )
        .await?;
        let d = decisions(true);
        let want = [
            "1 drop foreign key t1_r_fkey of t1",
            "4 add column t0.id (bigint)",
            "6 drop primary key of t0",
            "8 add primary key to t0 (id)",
            "11 add foreign key t1 (r) to t0",
        ];
        as_login(db, &Grants::own_database_through_role(db), async |conn| {
            applies_on(conn, db, &[t0(true)], &d, &want)
                .await
                .map(|_| ())
        })
        .await?;
        assert_eq!(fk_names(db, "t1").await, ["t1_r_fkey"], "same name");
        key_holds(db, "t1").await
    }
);

// ---- MySQL: `INNODB_FOREIGN` lists the keys the privilege views hide (roadmap P17)

/// `(major, minor, patch)` of the server's `VERSION()`.
#[cfg(feature = "mysql")]
async fn mysql_version(db: &TestDb) -> CanyonResult<(u32, u32, u32)> {
    let v: String = db.conn().query_one_for("SELECT VERSION()", &[]).await?;
    let mut parts = (v.split(|c: char| !c.is_ascii_digit())).map(|p| p.parse::<u32>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    Ok((next(), next(), next()))
}

/// The newest MySQL seen to show `INNODB_FOREIGN` without PROCESS. Only 8.0.16 and 26.7
/// were checked: a server in between that fails here moves this boundary, it isn't a
/// regression.
#[cfg(feature = "mysql")]
const NO_PROCESS_UP_TO: (u32, u32, u32) = (8, 0, 16);

// A login with every right on its database and none on `s1`: `REFERENTIAL_CONSTRAINTS`
// doesn't show `s1.t1`'s key, `INNODB_FOREIGN` and `INNODB_FOREIGN_COLS` do. 8.0.16 shows
// them to any login, later versions only with PROCESS (1227 without; seen on 26.7)
db_test_on!(
    mysql_innodb_foreign_lists_hidden_fks,
    "mysql",
    crate::constants::MYSQL_DS,
    async |db| {
        let s1 = fk_from_s1(db, false).await?;
        let version = mysql_version(db).await?;
        let fk_id = format!("{s1}/t1_r_fkey");
        let referential = format!(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.REFERENTIAL_CONSTRAINTS \
         WHERE CONSTRAINT_SCHEMA = '{s1}'"
        );
        let innodb = format!(
            "SELECT CONCAT(f.FOR_NAME, ' ', f.REF_NAME, ' ', c.FOR_COL_NAME, ' ', c.REF_COL_NAME) \
         FROM information_schema.INNODB_FOREIGN f \
         JOIN information_schema.INNODB_FOREIGN_COLS c ON c.ID = f.ID WHERE f.ID = '{fk_id}'"
        );
        let listed = format!("{s1}/t1 {}/t0 r id_old", db.name());
        let without = Grants::own_database_only(db);
        let with =
            Grants::own_database_only(db).and(|u| format!("GRANT PROCESS ON *.* TO '{u}'@'%'"));
        for (grants, process) in [(without, false), (with, true)] {
            as_login(db, &grants, async |conn| {
                let seen: i64 = conn.query_one_for(&referential, &[]).await?;
                assert_eq!(seen, 0, "the privilege views hide the key");
                let found: CanyonResult<String> = conn.query_one_for(&innodb, &[]).await;
                match found {
                    Ok(found) => assert_eq!(found, listed),
                    Err(e) => {
                        assert!(!process && has_code(&e, 1227), "{e}");
                        assert!(
                            version > NO_PROCESS_UP_TO,
                            "{version:?} asks for PROCESS: move NO_PROCESS_UP_TO below it ({e})"
                        );
                        return Ok(());
                    }
                }
                assert!(
                    process || version <= NO_PROCESS_UP_TO,
                    "listed without PROCESS on {version:?}: move NO_PROCESS_UP_TO up to it"
                );
                Ok(())
            })
            .await?;
        }
        Ok(())
    }
);
