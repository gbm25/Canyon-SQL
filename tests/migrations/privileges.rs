//! Migrations run by a login with fewer rights than the test's own: what each database
//! lets that login see and do, and what the plan and the run make of it. Every test
//! makes its logins (and roles) with [`as_login`], which drops them after, also when
//! the test fails.

use crate::support::migrations::plans::*;
use crate::support::migrations::*;
use crate::support::test_db::{
    TestDb, db_name, is_mysql_test_user, is_safe_name, now_secs, random_suffix,
};
use crate::support::{Backend, db_test, db_test_on, on_backend};
#[cfg(feature = "mysql")]
use canyon_migrations::error::AddBack;
use canyon_migrations::model::{Generated, TableDef};
use canyon_migrations::planning::{Conflict, NotRestorable, Warning};
use canyon_sql::CanyonResult;
use canyon_sql::connection::{DatabaseConnector, DbConnection};
use canyon_sql::core::SqlType;
use canyon_sql::migrations::MigrationError;
use std::error::Error;
use std::panic::AssertUnwindSafe;

/// The password of every login these tests make.
const PASSWORD: &str = "Canyon-test-pass-1";

/// A login (or role) name for this test's server, tagged `tag`: like a test database's
/// name, so the stale sweep finds it. MySQL names take 32 characters at most, so there
/// it's `cna_<hex>`, the shape the sweep looks for.
fn principal(db: &TestDb, tag: &str) -> String {
    let name = match db.backend() {
        Backend::Mysql => format!("cna_{:08x}", random_suffix()),
        _ => db_name(tag, now_secs(), random_suffix()),
    };
    let swept = match db.backend() {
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
        let (setup, teardown) = match db.backend() {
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
                mssql_teardown(&user),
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
        let see = match db.backend() {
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
        let (setup, teardown): (Vec<String>, Vec<String>) = match db.backend() {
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

    /// A login with `SELECT` on `player` only (PostgreSQL: and `USAGE` on `s1`, the
    /// schema the table moves to, so only the table's own grant decides).
    fn select_on_player(db: &TestDb, s1: &str) -> Self {
        let user = principal(db, "login");
        let p = PASSWORD;
        let (setup, teardown) = match db.backend() {
            Backend::Pg => (
                vec![
                    format!("CREATE ROLE \"{user}\" LOGIN PASSWORD '{p}'"),
                    format!("GRANT SELECT ON player TO \"{user}\""),
                    format!("GRANT USAGE ON SCHEMA {s1} TO \"{user}\""),
                ],
                vec![
                    format!("DROP OWNED BY \"{user}\""),
                    format!("DROP ROLE \"{user}\""),
                ],
            ),
            Backend::Mssql => (
                vec![
                    format!("CREATE LOGIN [{user}] WITH PASSWORD = '{p}', CHECK_POLICY = OFF"),
                    format!("CREATE USER [{user}] FOR LOGIN [{user}]"),
                    format!("GRANT SELECT ON player TO [{user}]"),
                ],
                mssql_teardown(&user),
            ),
            Backend::Mysql => (
                vec![
                    format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{p}'"),
                    format!("GRANT SELECT ON `{}`.player TO '{user}'@'%'", db.name()),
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

    /// Adds a statement to the setup, after the others.
    #[cfg(feature = "mysql")]
    fn and(mut self, sql: impl FnOnce(&str) -> String) -> Self {
        let sql = sql(&self.user);
        self.setup.push(sql);
        self
    }
}

/// Drops a SQL Server user and its login, ending the login's sessions first. A closed or
/// killed session can still be logging out for a moment (error 15434 on `DROP LOGIN`):
/// kill and try again, for up to 5 s.
fn mssql_teardown(user: &str) -> Vec<String> {
    vec![
        format!("DROP USER [{user}]"),
        format!(
            "DECLARE @tries int = 0; \
             WHILE 1 = 1 BEGIN \
               DECLARE @k nvarchar(max) = N''; \
               SELECT @k = @k + N'BEGIN TRY KILL ' + CAST(session_id AS nvarchar(10)) \
               + N' END TRY BEGIN CATCH IF ERROR_NUMBER() <> 6106 THROW; END CATCH;' \
               FROM sys.dm_exec_sessions WHERE login_name = N'{user}'; EXEC (@k); \
               BEGIN TRY DROP LOGIN [{user}]; BREAK; END TRY \
               BEGIN CATCH \
                 IF ERROR_NUMBER() <> 15434 OR @tries >= 50 THROW; \
                 SET @tries += 1; WAITFOR DELAY '00:00:00.100'; \
               END CATCH \
             END"
        ),
    ]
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
    as_login(db, &Grants::own_database_only(db), async |conn| {
        match db.backend() {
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
        }
    })
    .await?;
    assert_eq!(fk_names(db, &t1).await, ["t1_r_fkey"], "the key is there");
    key_holds(db, &t1).await
});

// Without the UNIQUE, the key of `s1.t1` needs t0's primary key. PostgreSQL sees it and
// the plan stops. MySQL hides it from the privilege views, but `INNODB_FOREIGN` shows it
// to a login with PROCESS: the plan stops too. SQL Server doesn't show it, and the run
// fails on the primary key and rolls back
db_test!(an_fk_the_login_cant_see_on_the_key_that_goes, async |db| {
    let s1 = fk_from_s1(db, false).await?;
    let t1 = format!("{s1}.t1");
    let d = decisions(true);
    let before = read(db, &[]).await;
    let rows_before = canyon_rows(db, &before).await?;
    let grants = match db.backend() {
        // `Grants::and` exists on MySQL builds only
        #[cfg(feature = "mysql")]
        Backend::Mysql => {
            Grants::own_database_only(db).and(|u| format!("GRANT PROCESS ON *.* TO '{u}'@'%'"))
        }
        _ => Grants::own_database_only(db),
    };
    as_login(db, &grants, async |conn| {
        match db.backend() {
            Backend::Pg => {
                let referenced = Conflict::KeyReferenced {
                    table: q("t0"),
                    columns: vec![id("id_old")],
                    referenced_by: q(&t1),
                };
                return refuses_on(conn, db, &[t0(true)], &d, &[referenced]).await;
            }
            Backend::Mysql => {
                let hidden = hidden_key(&t1, "t0", "id_old");
                return refuses_on(conn, db, &[t0(true)], &d, &[hidden]).await;
            }
            Backend::Mssql => {}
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
        // 3725: the constraint is referenced. Everything is rolled back
        assert_eq!(op, "drop primary key of t0");
        assert!(has_code(&err, 3725), "{err}");
        assert!(*transactional && *rolled_back, "{err}");
        Ok(())
    })
    .await?;
    let after = read(db, &[]).await;
    assert_eq!(after.model, before.model, "nothing applied");
    assert_eq!(
        after.canyon_tables, before.canyon_tables,
        "no Canyon tables"
    );
    assert_eq!(canyon_rows(db, &after).await?, rows_before, "no rows");
    assert_eq!(fk_names(db, &t1).await, ["t1_r_fkey"], "the key is there");
    key_holds(db, &t1).await
});

/// The conflict for the key `t1_r_fkey` of `t1` (the login can't see it) on `column` of
/// `table`.
fn hidden_key(t1: &str, table: &str, column: &str) -> Conflict {
    Conflict::HiddenForeignKey {
        table: q(table),
        columns: vec![id(column)],
        name: id("t1_r_fkey"),
        referenced_by: q(t1),
    }
}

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
// don't show in the privilege views, so the plan stops on a run that would work
db_test!(rights_on_another_schema_through_a_role, async |db| {
    let s1 = fk_from_s1(db, true).await?;
    let t1 = format!("{s1}.t1");
    let d = decisions(true);
    as_login(db, &Grants::s1_through_role(db, &s1), async |conn| {
        if db.backend() == Backend::Mysql {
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
// A table there without an entity isn't checked: its key is cycled and the run
// applies
db_test_on!(
    mysql_own_database_rights_through_a_role,
    mysql,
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
db_test_on!(mysql_innodb_foreign_lists_hidden_fks, mysql, async |db| {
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
    let with = Grants::own_database_only(db).and(|u| format!("GRANT PROCESS ON *.* TO '{u}'@'%'"));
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
});

// ---- MySQL: a run that breaks a key the login can't see (roadmap P17)

/// `t0 (id_old BIGINT PK, c0)` and `t2 (id PK, r BIGINT → t0 (id_old))`: `id_old` and
/// `r` change from `INT`, so the plan cycles `t2`'s key around the type change.
#[cfg(feature = "mysql")]
fn wider_keys() -> [canyon_migrations::model::TableDef; 2] {
    use canyon_migrations::model::TableDef;
    use canyon_sql::core::SqlType::{BigInt, Int};
    let t0 = TableDef::builder("T0", "t0")
        .column("id_old", BigInt, false)
        .primary_key(None)
        .column("c0", Int, true)
        .build()
        .unwrap();
    let t2 = TableDef::builder("T2", "t2")
        .column("id", Int, false)
        .primary_key(None)
        .column("r", BigInt, true)
        .foreign_key("t0", "id_old")
        .build()
        .unwrap();
    [t0, t2]
}

// `s1.t1`'s key to `t0.id_old` is hidden, and `id_old` changes type. A login that can
// read `INNODB_FOREIGN` (any on 8.0.16, with PROCESS on newer) stops at the plan.
// Without it, the run fails halfway at the type change (3780) after it dropped `t2`'s
// key: the key stays dropped, and the error lists it with the SQL that adds it back
db_test_on!(mysql_a_type_change_under_a_hidden_fk, mysql, async |db| {
    let s1 = fk_from_s1(db, false).await?;
    let t1 = format!("{s1}.t1");
    exec(
        db,
        &["CREATE TABLE t2 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
               CONSTRAINT t2_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))"],
    )
    .await?;
    let desired = wider_keys();
    let d = decisions(true);
    let version = mysql_version(db).await?;
    let with = Grants::own_database_only(db).and(|u| format!("GRANT PROCESS ON *.* TO '{u}'@'%'"));
    as_login(db, &with, async |conn| {
        let hidden = hidden_key(&t1, "t0", "id_old");
        refuses_on(conn, db, &desired, &d, &[hidden]).await
    })
    .await?;
    let before = read(db, &[]).await;
    let mut add_back = Vec::new();
    as_login(db, &Grants::own_database_only(db), async |conn| {
        if version <= NO_PROCESS_UP_TO {
            let hidden = hidden_key(&t1, "t0", "id_old");
            return refuses_on(conn, db, &desired, &d, &[hidden]).await;
        }
        let planned = plan_on(conn, db, &desired, &d).await?;
        let want = [
            "1 drop foreign key t2_r_fkey of t2",
            "7 change type of t0.id_old to bigint",
            "7 change type of t2.r to bigint",
            "11 add foreign key t2 (r) to t0",
        ];
        assert_eq!(
            planned.map(|ops| shown(&ops)),
            Ok(owned(&want)),
            "planned ops"
        );
        let err = run_on(conn, &desired, &d)
            .await
            .expect_err("the hidden key keeps the type");
        let MigrationError::Apply { op, .. } = &err else {
            panic!("not an apply error: {err}");
        };
        assert_eq!(op, "change type of t0.id_old to bigint");
        assert!(has_code(&err, 3780), "{err}");
        let (ran, missing_keys) = kept(&err);
        assert_eq!(
            ran,
            owned(&[
                "create table canyon_schema_snapshot",
                "create table canyon_migration_history",
                "drop foreign key t2_r_fkey of t2",
            ]),
            "{err}"
        );
        assert_eq!(missing(missing_keys), owned(&["t2.t2_r_fkey"]), "{err}");
        assert_eq!(missing_keys[0].add_back, AddBack::NextRun, "{err}");
        add_back.clone_from(&missing_keys[0].statements);
        Ok(())
    })
    .await?;
    if version <= NO_PROCESS_UP_TO {
        return Ok(());
    }
    // Nothing was added back, and the rest of the plan didn't run
    assert_eq!(
        fk_names(db, "t2").await,
        Vec::<String>::new(),
        "still dropped"
    );
    let history = texts(
        db,
        "SELECT CONCAT(op, ': ', status) FROM canyon_migration_history ORDER BY id",
    )
    .await?;
    let ran = [
        "create table canyon_schema_snapshot: ok",
        "create table canyon_migration_history: ok",
        "drop foreign key t2_r_fkey of t2: ok",
        "change type of t0.id_old to bigint: failed",
    ];
    let ran: Vec<Option<String>> = ran.iter().map(|r| Some((*r).to_owned())).collect();
    assert_eq!(history, ran, "the history says what ran");
    // The SQL in the error brings the database back to how it was
    let add_back: Vec<&str> = add_back.iter().map(String::as_str).collect();
    exec(db, &add_back).await?;
    assert_eq!(read(db, &[]).await.model, before.model, "as before");
    assert_eq!(
        fk_names(db, &t1).await,
        ["t1_r_fkey"],
        "the hidden key is there"
    );
    Ok(())
});

// Any MySQL: a run that fails (on purpose) after it dropped `t2`'s key leaves it dropped
// and lists it; the next run plans the rest and adds it back
db_test_on!(
    mysql_a_failed_run_lists_the_keys_it_dropped,
    mysql,
    async |db| {
        exec(
            db,
            &[
                T0,
                "CREATE TABLE t2 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
                 CONSTRAINT t2_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
            ],
        )
        .await?;
        let desired = wider_keys();
        let d = decisions(true);
        let want = [
            "1 drop foreign key t2_r_fkey of t2",
            "7 change type of t0.id_old to bigint",
            "7 change type of t2.r to bigint",
            "11 add foreign key t2 (r) to t0",
        ];
        let planned = plan_on(db.conn(), db, &desired, &d).await?;
        assert_eq!(
            planned.map(|ops| shown(&ops)),
            Ok(owned(&want)),
            "planned ops"
        );
        let before = read(db, &[]).await;
        // Canyon's two tables, then the drop
        let err = run_failing_on(db.conn(), &desired, &d, 3)
            .await
            .expect_err("a forced failure");
        let (_, missing_keys) = kept(&err);
        assert_eq!(missing(missing_keys), owned(&["t2.t2_r_fkey"]), "{err}");
        assert!(
            err.to_string().contains(
                "The run dropped these foreign keys and didn't get to add them back:\n    - `t2_r_fkey` of `t2`: the next run adds it back. Its SQL: ALTER TABLE `t2` ADD CONSTRAINT `t2_r_fkey`"
            ),
            "{err}"
        );
        assert_eq!(fk_names(db, "t2").await, Vec::<String>::new(), "dropped");
        assert_ne!(read(db, &[]).await.model, before.model, "not added back");
        let history = texts(
            db,
            "SELECT CONCAT(op, ': ', status) FROM canyon_migration_history ORDER BY id",
        )
        .await?;
        let ran = [
            "create table canyon_schema_snapshot: ok",
            "create table canyon_migration_history: ok",
            "drop foreign key t2_r_fkey of t2: ok",
            "forced failure: failed",
        ];
        let ran: Vec<Option<String>> = ran.iter().map(|r| Some((*r).to_owned())).collect();
        assert_eq!(history, ran, "the history says what ran");
        applies_on(db.conn(), db, &desired, &d, &want[1..]).await?;
        assert_eq!(fk_names(db, "t2").await, ["t2_r_fkey"], "same name");
        Ok(())
    }
);

// The forced failure comes after `t0.id_old` became BIGINT and before `t2.r` did: `t2`'s
// key is listed with its SQL, which MySQL refuses until `t2.r` changes too (3780). Since
// `t2` has an entity, the next run changes `t2.r` and adds the key
db_test_on!(
    mysql_a_key_whose_sql_fails_now_comes_back_on_the_next_run,
    mysql,
    async |db| {
        exec(
            db,
            &[
                T0,
                "CREATE TABLE t2 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
                 CONSTRAINT t2_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
            ],
        )
        .await?;
        let desired = wider_keys();
        let d = decisions(true);
        // Canyon's two tables, the drop, `t0.id_old`
        let err = run_failing_on(db.conn(), &desired, &d, 4)
            .await
            .expect_err("a forced failure");
        let (_, missing_keys) = kept(&err);
        assert_eq!(missing(missing_keys), owned(&["t2.t2_r_fkey"]), "{err}");
        let key = &missing_keys[0];
        assert_eq!(key.add_back, AddBack::NextRun, "{err}");
        assert!(
            key.statements[0].contains("ADD CONSTRAINT `t2_r_fkey`"),
            "{err}"
        );
        let refused = db.conn().execute(&key.statements[0], &[]).await;
        assert!(
            refused.as_ref().is_err_and(|e| has_code(e, 3780)),
            "{refused:?}"
        );
        assert_eq!(
            fk_names(db, "t2").await,
            Vec::<String>::new(),
            "still dropped"
        );
        let history = texts(
            db,
            "SELECT CONCAT(op, ': ', status) FROM canyon_migration_history ORDER BY id",
        )
        .await?;
        let last = history.last().cloned().flatten();
        assert_eq!(last.as_deref(), Some("forced failure: failed"));
        let want = [
            "7 change type of t2.r to bigint",
            "11 add foreign key t2 (r) to t0",
        ];
        applies_on(db.conn(), db, &desired, &d, &want).await?;
        assert_eq!(fk_names(db, "t2").await, ["t2_r_fkey"], "same name");
        Ok(())
    }
);

// MySQL: `t1` has no entity, and its key is cycled around `t0`'s new primary key. A run
// that fails (on purpose) after the drop lists the key for adding back by hand: the next
// run plans nothing for it. Its SQL brings the database back to how it was
db_test_on!(
    mysql_a_key_without_an_entity_left_dropped_is_added_by_hand,
    mysql,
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
        let before = read(db, &[]).await;
        // Canyon's two tables, then the drop
        let err = run_failing_on(db.conn(), &[t0(true)], &d, 3)
            .await
            .expect_err("a forced failure");
        let (_, missing_keys) = kept(&err);
        assert_eq!(missing(missing_keys), owned(&["t1.t1_r_fkey"]), "{err}");
        let key = &missing_keys[0];
        assert_eq!(key.add_back, AddBack::ByHand, "{err}");
        assert!(
            err.to_string().contains(
                "`t1_r_fkey` of `t1`: its table has no entity, add it back by hand: ALTER TABLE `t1` ADD CONSTRAINT `t1_r_fkey`"
            ),
            "{err}"
        );
        // The next run doesn't know about it
        let planned = plan_on(db.conn(), db, &[t0(true)], &d).await?;
        assert_eq!(
            planned.map(|ops| shown(&ops)),
            Ok(owned(&want[1..4])),
            "planned ops"
        );
        let add_back: Vec<&str> = key.statements.iter().map(String::as_str).collect();
        exec(db, &add_back).await?;
        let after = read(db, &[]).await;
        assert_eq!(after.model, before.model, "as before");
        applies_on(db.conn(), db, &[t0(true)], &d, &want).await?;
        assert_eq!(fk_names(db, "t1").await, ["t1_r_fkey"], "same name");
        key_holds(db, "t1").await
    }
);

// MySQL: dropping the primary key a foreign key uses when only a UNIQUE that starts with
// its columns is left. 8.0.16 takes it (the key moves to that index), 26.7 refuses it
// (1553), as it refuses a new key to such a prefix (6125). Canyon counts only a whole
// key (`planning/hidden.rs` `serves`). Only 8.0.16 and 26.7 were checked
db_test_on!(
    mysql_a_prefix_unique_doesnt_keep_a_key_on_new_servers,
    mysql,
    async |db| {
        let version = mysql_version(db).await?;
        exec(
            db,
            &[
                "CREATE TABLE t0 (id_old INT NOT NULL PRIMARY KEY, x INT NOT NULL, \
                 UNIQUE KEY t0_u (id_old, x))",
                "CREATE TABLE t1 (r INT, CONSTRAINT t1_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
            ],
        )
        .await?;
        let dropped = db
            .conn()
            .execute("ALTER TABLE t0 DROP PRIMARY KEY", &[])
            .await;
        match dropped {
            Ok(_) => assert!(version <= (8, 0, 16), "{version:?} takes it"),
            Err(e) => {
                assert!(has_code(&e, 1553), "{e}");
                assert!(version > (8, 0, 16), "{version:?} refuses it");
            }
        }
        Ok(())
    }
);

// ---- MySQL: names with other characters, warnings, keys dropped for good

/// The plan's warnings for `desired`, as `conn` sees the database (MySQL).
#[cfg(feature = "mysql")]
async fn mysql_warnings(
    conn: &DatabaseConnector,
    desired: &[canyon_migrations::model::TableDef],
    d: &canyon_migrations::planning::Decisions,
) -> CanyonResult<Vec<canyon_migrations::planning::Warning>> {
    use canyon_sql::query::querybuilder::syntax::dialect::MySql;
    let mut s = settings(5);
    s.allow_destructive = d.allow_destructive;
    let staged =
        canyon_migrations::runner::prepare_one::<MySql>(conn, "uniques", desired, &s, d, false)
            .await?;
    Ok(staged.warnings().to_vec())
}

/// `t0 (id_old, c0)` as `T0` makes it, plus `c1` when `c1`, or with `id_old` a
/// `BIGINT` when `wider`.
#[cfg(feature = "mysql")]
fn t0_as(wider: bool, c1: bool) -> canyon_migrations::model::TableDef {
    use canyon_migrations::model::TableDef;
    use canyon_sql::core::SqlType::{BigInt, Int};
    let t = TableDef::builder("T0", "t0")
        .column("id_old", if wider { BigInt } else { Int }, false)
        .primary_key(None)
        .column("c0", Int, true);
    let t = if c1 { t.column("c1", Int, true) } else { t };
    t.build().unwrap()
}

// The database's name has a `-` (the test's tag), and so has the hidden table's.
// `INNODB_FOREIGN` writes them as they are (no `@002d`, also for `résumé`): both hidden
// keys stop the plan
#[cfg(feature = "mysql")]
async fn mysql_hidden_keys_with_other_characters(datasource: &str) -> CanyonResult<()> {
    use canyon_migrations::model::Ident;
    TestDb::with(datasource, "hidden-dash", async |db| {
        assert!(db.name().ends_with("_hidden-dash"), "{}", db.name());
        let s1 = db.schema("s1");
        let main = db.name();
        exec(db, &[T0]).await?;
        for (table, key) in [("monthly-summary", "k_summary"), ("résumé", "k_resume")] {
            let sql = format!(
                "CREATE TABLE `{s1}`.`{table}` (id INT NOT NULL PRIMARY KEY, r INT NULL, \
                 CONSTRAINT `{key}` FOREIGN KEY (r) REFERENCES `{main}`.t0 (id_old))"
            );
            let create_schema = format!("CREATE DATABASE IF NOT EXISTS `{s1}`");
            exec(db, &[&create_schema, &sql]).await?;
        }
        let desired = [t0_as(true, false)];
        let d = decisions(true);
        let hidden = |table: &str, key: &str| Conflict::HiddenForeignKey {
            table: q("t0"),
            columns: vec![id("id_old")],
            name: id(key),
            // Names Canyon's entities can't have: as the catalog gives them
            referenced_by: canyon_migrations::model::QualifiedName {
                schema: Some(Ident::from_catalog(&s1)),
                name: Ident::from_catalog(table),
            },
        };
        let want = [
            hidden("résumé", "k_resume"),
            hidden("monthly-summary", "k_summary"),
        ];
        let with =
            Grants::own_database_only(db).and(|u| format!("GRANT PROCESS ON *.* TO '{u}'@'%'"));
        as_login(db, &with, async |conn| {
            refuses_on(conn, db, &desired, &d, &want).await
        })
        .await
    })
    .await
}
on_backend!(mysql_hidden_keys_with_other_characters, mysql);

// Names in capitals: entity `Team` with the key `Id`, a hidden key into it. With
// lower_case_table_names 1 / 2 InnoDB keeps `team` while Canyon plans with `Team`, and the
// key column the entity now spells `id` is `Id` in the database (column names ignore
// case on every MySQL). The hidden key still stops a plan that breaks it
#[cfg(feature = "mysql")]
async fn mysql_hidden_keys_with_names_in_capitals(datasource: &str) -> CanyonResult<()> {
    TestDb::with(datasource, "hidden_case", async |db| {
        let s1 = db.schema("s1");
        let main = db.name();
        let team = |key: &str, ty: SqlType| {
            TableDef::builder("Team", "Team")
                .column(key, ty, false)
                .primary_key(None)
                .build()
                .unwrap()
        };
        let d = decisions(true);
        run_on(db.conn(), &[team("Id", SqlType::Int)], &d)
            .await
            .unwrap_or_else(|e| panic!("the first run failed: {e}"));
        let t1 = format!(
            "CREATE TABLE `{s1}`.t1 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
             CONSTRAINT k_team FOREIGN KEY (r) REFERENCES `{main}`.`Team` (`Id`))"
        );
        let create_schema = format!("CREATE DATABASE IF NOT EXISTS `{s1}`");
        exec(db, &[&create_schema, &t1]).await?;
        // Only the case changes: nothing to do, and the key isn't touched
        let same = [team("id", SqlType::Int)];
        // A wider key breaks it
        let wider = [team("id", SqlType::BigInt)];
        let want = [Conflict::HiddenForeignKey {
            table: q("Team"),
            columns: vec![id("id")],
            name: id("k_team"),
            referenced_by: q(&format!("{s1}.t1")),
        }];
        let with =
            Grants::own_database_only(db).and(|u| format!("GRANT PROCESS ON *.* TO '{u}'@'%'"));
        as_login(db, &with, async |conn| {
            let planned = plan_on(conn, db, &same, &d).await?.map(|ops| shown(&ops));
            assert_eq!(planned, Ok(Vec::new()), "a case-only change plans nothing");
            refuses_on(conn, db, &wider, &d, &want).await
        })
        .await
    })
    .await
}
on_backend!(mysql_hidden_keys_with_names_in_capitals, mysql);

// A login without PROCESS on a server that asks for it: a change that could break a key
// into `t0` gets a warning that the hidden keys weren't checked; a change that can't
// doesn't. On 8.0.16 any login reads `INNODB_FOREIGN`: the conflict instead
db_test_on!(
    mysql_no_process_warns_when_a_key_could_break,
    mysql,
    async |db| {
        use canyon_migrations::planning::Warning;
        let s1 = fk_from_s1(db, false).await?;
        let version = mysql_version(db).await?;
        let d = decisions(true);
        as_login(db, &Grants::own_database_only(db), async |conn| {
            let added = [t0_as(false, true)];
            assert_eq!(
                mysql_warnings(conn, &added, &d).await?,
                [],
                "no key at risk"
            );
            let wider = [t0_as(true, false)];
            if version <= NO_PROCESS_UP_TO {
                let hidden = hidden_key(&format!("{s1}.t1"), "t0", "id_old");
                return refuses_on(conn, db, &wider, &d, &[hidden]).await;
            }
            let warnings = mysql_warnings(conn, &wider, &d).await?;
            assert_eq!(
                warnings,
                [Warning::HiddenKeysUnchecked {
                    tables: vec![q("t0")],
                    no_view: false,
                }]
            );
            let text = warnings[0].to_string();
            assert!(
                text.contains(
                    "couldn't check `t0` for hidden foreign keys: it needs the `PROCESS` privilege"
                ) && text.contains("`SELECT` on the tables that have those keys")
                    && text.ends_with("another login that has `PROCESS`."),
                "{text}"
            );
            Ok(())
        })
        .await
    }
);

// `t2`'s entity no longer has its foreign key: the plan drops it for good. A run that
// fails (on purpose) after the drop leaves it dropped and doesn't list it (the plan wanted
// it gone); the next run does the rest
db_test_on!(
    mysql_a_failed_run_leaves_a_key_the_plan_drops_dropped,
    mysql,
    async |db| {
        use canyon_migrations::model::TableDef;
        use canyon_sql::core::SqlType::Int;
        exec(
            db,
            &[
                T0,
                "CREATE TABLE t2 (id INT NOT NULL PRIMARY KEY, r INT NULL, \
                 CONSTRAINT t2_r_fkey FOREIGN KEY (r) REFERENCES t0 (id_old))",
            ],
        )
        .await?;
        let t2 = TableDef::builder("T2", "t2")
            .column("id", Int, false)
            .primary_key(None)
            .column("r", Int, true)
            .build()
            .unwrap();
        let desired = [t0_as(false, true), t2];
        let d = decisions(true);
        let want = [
            "1 drop foreign key t2_r_fkey of t2",
            "4 add column t0.c1 (integer)",
        ];
        let planned = plan_on(db.conn(), db, &desired, &d).await?;
        assert_eq!(
            planned.map(|ops| shown(&ops)),
            Ok(owned(&want)),
            "planned ops"
        );
        // Canyon's two tables, then the drop
        let err = run_failing_on(db.conn(), &desired, &d, 3)
            .await
            .expect_err("a forced failure");
        let (ran, missing_keys) = kept(&err);
        assert_eq!(
            ran.last().map(String::as_str),
            Some("drop foreign key t2_r_fkey of t2"),
            "{err}"
        );
        assert_eq!(missing(missing_keys), Vec::<String>::new(), "{err}");
        assert!(!err.to_string().contains("didn't get to add"), "{err}");
        assert_eq!(fk_names(db, "t2").await, Vec::<String>::new(), "dropped");
        let history = texts(
            db,
            "SELECT CONCAT(op, ': ', status) FROM canyon_migration_history ORDER BY id",
        )
        .await?;
        let last = history.last().cloned().flatten();
        assert_eq!(last.as_deref(), Some("forced failure: failed"));
        applies_on(db.conn(), db, &desired, &d, &want[1..]).await?;
        assert_eq!(fk_names(db, "t2").await, Vec::<String>::new(), "dropped");
        Ok(())
    }
);

// ---- grants on a renamed or moved table

/// The login can still read `table`.
async fn reads(conn: &DatabaseConnector, table: &str) -> bool {
    conn.execute(&format!("SELECT COUNT(*) FROM {table}"), &[])
        .await
        .is_ok()
}

// PostgreSQL keeps the grants through both. SQL Server keeps them through `sp_rename`
// and drops them on `ALTER SCHEMA … TRANSFER`. MySQL's `RENAME TABLE` leaves them on the
// old name, both times. The plan warns exactly where they go
db_test!(grants_after_a_rename_or_a_move, async |db| {
    let s1 = db.schema("s1");
    let (create_schema, _) = other_schema(db, &s1);
    let player = |schema: Option<&str>, name: &str| {
        let b = TableDef::builder("Player", name);
        let b = match schema {
            Some(s) => b.schema(s),
            None => b,
        };
        b.column("id", SqlType::Int, false)
            .primary_key(None)
            .build()
            .unwrap()
    };
    let d = decisions(false);
    run_on(db.conn(), &[player(None, "player")], &d).await?;
    exec(db, &[&create_schema]).await?;
    let mysql = db.backend() == Backend::Mysql;
    let grants_lost = |from: &str, to: &str| {
        vec![Warning::GrantsDontFollow {
            from: q(from),
            to: q(to),
            left_on_old_name: mysql,
        }]
    };
    let grants = Grants::select_on_player(db, &s1);
    #[cfg(feature = "mysql")]
    let user = grants.user.clone();
    as_login(db, &grants, async |conn| {
        assert!(reads(conn, "player").await, "the login reads it");

        let report = report_on(db.conn(), &[player(None, "players")], &d).await?;
        let warnings = &report.datasources[0].warnings;
        assert_eq!(reads(conn, "players").await, !mysql, "after the rename");
        let want = if mysql {
            grants_lost("player", "players")
        } else {
            vec![]
        };
        assert_eq!(warnings, &want, "rename");
        #[cfg(feature = "mysql")]
        if mysql {
            let sql = format!(
                "SELECT Table_name FROM mysql.tables_priv WHERE User = '{user}' AND Db = '{}'",
                db.name()
            );
            let left = texts(db, &sql).await?;
            assert_eq!(left, [Some("player".to_owned())], "left on the old name");
            // So the move has a grant to lose
            let again = format!("GRANT SELECT ON `{}`.players TO '{user}'@'%'", db.name());
            exec(db, &[&again]).await?;
            assert!(reads(conn, "players").await, "granted again");
        }

        let moved = format!("{s1}.players");
        let report = report_on(db.conn(), &[player(Some(&s1), "players")], &d).await?;
        let warnings = &report.datasources[0].warnings;
        match db.backend() {
            Backend::Pg => {
                assert!(reads(conn, &moved).await, "after the move");
                assert_eq!(warnings, &[], "move");
            }
            Backend::Mssql | Backend::Mysql => {
                assert!(!reads(conn, &moved).await, "after the move");
                assert_eq!(warnings, &grants_lost("players", &moved), "move");
            }
        }
        Ok(())
    })
    .await
});

// ---- grants on a rebuilt table

/// `player (id INT PK, name)`, its key generated by the database when `identity`.
fn player_table(name: &str, identity: bool) -> TableDef {
    TableDef::builder("Player", name)
        .column("id", SqlType::Int, false)
        .primary_key(identity.then_some(Generated::Identity))
        .column("name", SqlType::Text { max_len: Some(100) }, false)
        .build()
        .unwrap()
}

// A new identity is a rebuild on SQL Server only: the new table has none of the old
// one's permissions. The others change the column in place and keep them. With a rename
// in the same run, one warning under the final name
db_test!(grants_after_a_rebuild, async |db| {
    let s1 = db.schema("s1");
    let (create_schema, _) = other_schema(db, &s1);
    let d = decisions(false);
    run_on(db.conn(), &[player_table("player", false)], &d).await?;
    exec(db, &[&create_schema]).await?;
    let (mssql, mysql) = (
        db.backend() == Backend::Mssql,
        db.backend() == Backend::Mysql,
    );
    let grants = Grants::select_on_player(db, &s1);
    let user = grants.user.clone();
    as_login(db, &grants, async |conn| {
        assert!(reads(conn, "player").await, "the login reads it");

        let report = report_on(db.conn(), &[player_table("player", true)], &d).await?;
        let warnings = &report.datasources[0].warnings;
        assert_eq!(reads(conn, "player").await, !mssql, "after the identity");
        let want = if mssql {
            vec![Warning::RebuildDropsGrants { table: q("player") }]
        } else {
            vec![]
        };
        assert_eq!(warnings, &want, "identity added");
        if mssql {
            // So the next rebuild has a grant to lose
            exec(db, &[&format!("GRANT SELECT ON player TO [{user}]")]).await?;
            assert!(reads(conn, "player").await, "granted again");
        }

        let report = report_on(db.conn(), &[player_table("players", false)], &d).await?;
        let warnings = &report.datasources[0].warnings;
        assert_eq!(reads(conn, "players").await, !(mssql || mysql), "renamed");
        let want = if mssql || mysql {
            vec![Warning::GrantsDontFollow {
                from: q("player"),
                to: q("players"),
                left_on_old_name: mysql,
            }]
        } else {
            vec![]
        };
        assert_eq!(warnings, &want, "identity dropped and renamed");
        Ok(())
    })
    .await
});

/// What each catalog query of [`mssql_what_a_rebuild_loses`] found, by its label.
#[cfg(feature = "mssql")]
type Found<'a> = Vec<(&'a str, Vec<Option<String>>)>;

// What a SQL Server rebuild leaves behind. Canyon makes the new table from what it
// manages (columns, defaults, primary key, UNIQUE constraints, foreign keys), so a
// hand-made index, a trigger, a CHECK, a UNIQUE's options (`DESC`), a column mask, the
// comments (extended properties) and every GRANT and DENY go with the old table.
// Keeping them is roadmap P20
db_test_on!(mssql_what_a_rebuild_loses, mssql, async |db| {
    let d = decisions(false);
    run_on(db.conn(), &[player_table("player", false)], &d).await?;
    let mut grants = Grants::select_on_player(db, "dbo");
    let user = grants.user.clone();
    grants
        .setup
        .push(format!("DENY INSERT ON player TO [{user}]"));
    exec(
        db,
        &[
            "INSERT INTO player (id, name) VALUES (1, N'a')",
            "CREATE INDEX player_name_idx ON player (name DESC)",
            "ALTER TABLE player ADD CONSTRAINT player_name_key \
                 UNIQUE NONCLUSTERED (name DESC)",
            "ALTER TABLE player ADD CONSTRAINT player_name_check CHECK (name <> N'')",
            "ALTER TABLE player ALTER COLUMN name ADD MASKED WITH (FUNCTION = 'default()')",
            // Alone in its batch
            "EXEC('CREATE TRIGGER player_touch ON player AFTER INSERT AS SET NOCOUNT ON')",
            "EXEC sp_addextendedproperty N'MS_Description', N'the players', \
                 N'SCHEMA', N'dbo', N'TABLE', N'player'",
            "EXEC sp_addextendedproperty N'MS_Description', N'shown name', \
                 N'SCHEMA', N'dbo', N'TABLE', N'player', N'COLUMN', N'name'",
        ],
    )
    .await?;
    let of_player = |sql: &str| sql.replace("{t}", "OBJECT_ID(N'dbo.player')");
    let queries = [
        (
            "indexes",
            of_player(
                "SELECT name FROM sys.indexes WHERE object_id = {t} \
                     AND is_primary_key = 0 AND is_unique_constraint = 0 AND name IS NOT NULL",
            ),
        ),
        (
            "uniques",
            of_player(
                "SELECT i.name + CASE WHEN c.is_descending_key = 1 THEN N' desc' ELSE N'' END \
                     FROM sys.indexes i JOIN sys.index_columns c \
                     ON c.object_id = i.object_id AND c.index_id = i.index_id \
                     WHERE i.object_id = {t} AND i.is_unique_constraint = 1",
            ),
        ),
        (
            "checks",
            of_player("SELECT name FROM sys.check_constraints WHERE parent_object_id = {t}"),
        ),
        (
            "masks",
            of_player("SELECT name FROM sys.masked_columns WHERE object_id = {t}"),
        ),
        (
            "triggers",
            of_player("SELECT name FROM sys.triggers WHERE parent_id = {t}"),
        ),
        (
            "comments",
            of_player(
                "SELECT CAST(value AS nvarchar(100)) FROM sys.extended_properties \
                     WHERE class = 1 AND major_id = {t} ORDER BY minor_id",
            ),
        ),
        (
            "permissions",
            of_player(
                "SELECT state_desc + N' ' + permission_name FROM sys.database_permissions \
                     WHERE class = 1 AND major_id = {t} ORDER BY state_desc",
            ),
        ),
    ];
    let read_all = async || -> CanyonResult<Found<'_>> {
        let mut out = Vec::new();
        for (what, sql) in &queries {
            out.push((*what, texts(db, sql).await?));
        }
        Ok(out)
    };
    as_login(db, &grants, async |conn| {
        assert_eq!(
            read_all().await?,
            [
                ("indexes", some(&["player_name_idx"])),
                ("uniques", some(&["player_name_key desc"])),
                ("checks", some(&["player_name_check"])),
                ("masks", some(&["name"])),
                ("triggers", some(&["player_touch"])),
                ("comments", some(&["the players", "shown name"])),
                ("permissions", some(&["DENY INSERT", "GRANT SELECT"])),
            ],
            "before the rebuild"
        );
        let report = report_on(db.conn(), &[player_table("player", true)], &d).await?;
        assert_eq!(
            report.datasources[0].warnings,
            [
                Warning::RebuildDropsMasks {
                    table: q("player"),
                    columns: vec![id("name")],
                },
                Warning::RebuildDropsGrants { table: q("player") }
            ]
        );
        assert_eq!(
            read_all().await?,
            [
                ("indexes", vec![]),
                // The UNIQUE comes back without its options
                ("uniques", some(&["player_name_key"])),
                ("checks", vec![]),
                ("masks", vec![]),
                ("triggers", vec![]),
                ("comments", vec![]),
                ("permissions", vec![]),
            ],
            "after the rebuild"
        );
        assert!(!reads(conn, "player").await, "the grant is gone");
        // The rows and the key stay
        let rows = texts(db, "SELECT name FROM player").await?;
        assert_eq!(rows, some(&["a"]), "rows");
        Ok(())
    })
    .await
});

// A login without `UNMASK` reads a masked column as the mask, and a rebuild copies the
// rows with a plain `INSERT … SELECT`: the new table would get the masked values for
// good. The plan stops before anything runs
db_test_on!(
    mssql_a_rebuild_stops_when_the_login_cant_unmask,
    mssql,
    async |db| {
        let d = decisions(false);
        run_on(db.conn(), &[player_table("player", false)], &d).await?;
        exec(
            db,
            &[
                "INSERT INTO player (id, name) VALUES (1, N'secret')",
                "ALTER TABLE player ALTER COLUMN name ADD MASKED WITH (FUNCTION = 'default()')",
            ],
        )
        .await?;
        let grants = Grants::own_database_only(db);
        as_login(db, &grants, async |conn| {
            refuses_on(
                conn,
                db,
                &[player_table("player", true)],
                &d,
                &[Conflict::RebuildCopiesMasks {
                    table: q("player"),
                    columns: vec![id("name")],
                }],
            )
            .await
        })
        .await?;
        let rows = texts(db, "SELECT name FROM player").await?;
        assert_eq!(rows, some(&["secret"]), "the values stay");
        Ok(())
    }
);

// A login that can read the real values rebuilds the table: `UNMASK` on the database
// (every version), or on 2022 and later on the column, the table or the schema
db_test_on!(
    mssql_a_rebuild_goes_on_when_the_login_can_unmask,
    mssql,
    async |db| {
        let d = decisions(false);
        let major: Vec<Option<String>> = texts(
            db,
            "SELECT CAST(SERVERPROPERTY('ProductMajorVersion') AS nvarchar(10))",
        )
        .await?;
        let major: u32 = major[0].as_deref().unwrap_or("0").parse().unwrap_or(0);
        let mut grants_to: Vec<&str> = vec!["TO"];
        if major >= 16 {
            grants_to.extend([
                "ON dbo.player(name) TO",
                "ON dbo.player TO",
                "ON SCHEMA::dbo TO",
            ]);
        }
        for grant in grants_to {
            run_on(db.conn(), &[player_table("player", false)], &d).await?;
            exec(
                db,
                &[
                    "INSERT INTO player (id, name) VALUES (1, N'secret')",
                    "ALTER TABLE player ALTER COLUMN name ADD MASKED WITH (FUNCTION = 'default()')",
                ],
            )
            .await?;
            let mut grants = Grants::own_database_only(db);
            let user = grants.user.clone();
            grants.setup.push(format!("GRANT UNMASK {grant} [{user}]"));
            as_login(db, &grants, async |conn| {
                let report = report_on(conn, &[player_table("player", true)], &d).await?;
                assert_eq!(
                    report.datasources[0].warnings,
                    [
                        Warning::RebuildDropsMasks {
                            table: q("player"),
                            columns: vec![id("name")],
                        },
                        Warning::RebuildDropsGrants { table: q("player") }
                    ],
                    "GRANT UNMASK {grant}"
                );
                Ok(())
            })
            .await?;
            let rows = texts(db, "SELECT name FROM player").await?;
            assert_eq!(
                rows,
                some(&["secret"]),
                "GRANT UNMASK {grant}: the real values"
            );
            exec(db, &["DROP TABLE player"]).await?;
        }
        // A denied column stops it even with `UNMASK` on the database (2022 and later)
        if major >= 16 {
            run_on(db.conn(), &[player_table("player", false)], &d).await?;
            exec(
                db,
                &["ALTER TABLE player ALTER COLUMN name ADD MASKED WITH (FUNCTION = 'default()')"],
            )
            .await?;
            let mut grants = Grants::own_database_only(db);
            let user = grants.user.clone();
            grants.setup.push(format!("GRANT UNMASK TO [{user}]"));
            grants
                .setup
                .push(format!("DENY UNMASK ON dbo.player(name) TO [{user}]"));
            as_login(db, &grants, async |conn| {
                refuses_on(
                    conn,
                    db,
                    &[player_table("player", true)],
                    &d,
                    &[Conflict::RebuildCopiesMasks {
                        table: q("player"),
                        columns: vec![id("name")],
                    }],
                )
                .await
            })
            .await?;
        }
        Ok(())
    }
);

/// Each of `v`, as the rows [`texts`] returns.
#[cfg(feature = "mssql")]
fn some(v: &[&str]) -> Vec<Option<String>> {
    v.iter().map(|s| Some((*s).to_owned())).collect()
}

fn referenced_league() -> TableDef {
    TableDef::builder("League", "league")
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .build()
        .unwrap()
}

fn referencing(table: &str) -> TableDef {
    TableDef::builder("Player", table)
        .column("id", SqlType::Int, false)
        .primary_key(None)
        .column("league", SqlType::Int, true)
        .foreign_key("league", "id")
        .build()
        .unwrap()
}

/// A login that may read the test's tables and, on MySQL, alter them but not hold
/// `REFERENCES` on them; `references` adds it on `league` alone: `"league"` for a table
/// grant, `"league (id)"` for a column grant.
fn without_references(db: &TestDb, references: Option<&str>) -> Grants {
    let user = principal(db, "noref");
    let p = PASSWORD;
    let name = db.name();
    let (setup, teardown) = match db.backend() {
        Backend::Pg => (
            vec![
                format!("CREATE ROLE \"{user}\" LOGIN PASSWORD '{p}'"),
                format!("GRANT USAGE, CREATE ON SCHEMA public TO \"{user}\""),
                format!("GRANT SELECT ON ALL TABLES IN SCHEMA public TO \"{user}\""),
            ],
            vec![
                format!("DROP OWNED BY \"{user}\""),
                format!("DROP ROLE \"{user}\""),
            ],
        ),
        Backend::Mssql => (
            vec![
                format!("CREATE LOGIN [{user}] WITH PASSWORD = '{p}', CHECK_POLICY = OFF"),
                format!("CREATE USER [{user}] FOR LOGIN [{user}]"),
                format!("GRANT SELECT, VIEW DEFINITION ON SCHEMA::dbo TO [{user}]"),
            ],
            mssql_teardown(&user),
        ),
        Backend::Mysql => {
            let mut setup = vec![
                format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{p}'"),
                format!(
                    "GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX \
                     ON `{name}`.* TO '{user}'@'%'"
                ),
            ];
            if let Some(on) = references {
                let (table, columns) = on.split_once(' ').unwrap_or((on, ""));
                setup.push(format!(
                    "GRANT REFERENCES {columns} ON `{name}`.{table} TO '{user}'@'%'"
                ));
            }
            (setup, vec![format!("DROP USER '{user}'@'%'")])
        }
    };
    Grants {
        user,
        setup,
        teardown,
    }
}

/// The plan's warnings about `REFERENCES`, planned through `conn`.
async fn references_warnings(
    conn: &DatabaseConnector,
    desired: &[TableDef],
    d: &canyon_migrations::planning::Decisions,
) -> CanyonResult<Vec<Warning>> {
    let plan =
        canyon_sql::migrations::plan_models_with(&target_on(conn, d), desired, Some(d)).await?;
    let one = plan.datasources.into_iter().next().expect("one datasource");
    assert!(one.outcome.is_ok(), "{:?}", one.outcome);
    Ok((one.warnings.into_iter())
        .filter(|w| matches!(w, Warning::NoReferencesGrant { .. }))
        .collect())
}

// MySQL renames a table's keys by dropping them and adding them back, and the add needs
// REFERENCES on the target. The privilege views show only direct grants: none seen is a
// warning (a role may still give it). The other two rename keys in place and never ask
db_test!(
    a_key_added_back_needs_references_on_its_target,
    async |db| {
        let d = decisions(false);
        run_on(db.conn(), &[referenced_league(), referencing("player")], &d).await?;
        let mut renamed = d.clone();
        (renamed.table_renames).insert(q("player"), Some(q("players")));
        let want = [referenced_league(), referencing("players")];
        as_login(db, &without_references(db, None), async |conn| {
            let found = references_warnings(conn, &want, &renamed).await?;
            if db.backend() != Backend::Mysql {
                assert_eq!(found, [], "never asked");
                return Ok(());
            }
            assert_eq!(
                found,
                [Warning::NoReferencesGrant {
                    table: q("players"),
                    name: id("players_league_fkey"),
                    target: q("league"),
                }]
            );
            // It was right: the add fails, the key stays dropped
            let err = run_on(conn, &want, &renamed)
                .await
                .expect_err("no REFERENCES");
            assert!(has_code(&err, 1142), "{err}");
            let (_, missing_keys) = kept(&err);
            assert_eq!(missing(missing_keys), ["players.players_league_fkey"]);
            Ok(())
        })
        .await?;
        if db.backend() != Backend::Mysql {
            return Ok(());
        }
        // A column grant shows: no warning (planned only)
        as_login(
            db,
            &without_references(db, Some("league (id)")),
            async |conn| {
                assert_eq!(references_warnings(conn, &want, &renamed).await?, []);
                Ok(())
            },
        )
        .await?;
        // A table grant shows: no warning, the run adds the key back
        as_login(db, &without_references(db, Some("league")), async |conn| {
            assert_eq!(references_warnings(conn, &want, &renamed).await?, []);
            run_on(conn, &want, &renamed).await?;
            Ok(())
        })
        .await?;
        assert_eq!(fk_names(db, "players").await, ["players_league_fkey"]);
        Ok(())
    }
);
