//! The datasources to migrate, and the order we take their locks in.

use crate::error::MigrationError;
use crate::memory::DATASOURCE_MAX_LEN;
use crate::runner::MigrationsConfig;
use canyon_core::canyon::Canyon;
use canyon_core::connection::datasources::DatasourceConfig;
use canyon_core::connection::db_connector::DatabaseConnector;

/// Which database a datasource points at: backend, host (lowercase), the port it really
/// connects to, and database name. We take the locks sorted by it. The default value
/// (unknown, port 0) keeps the configured order.
///
/// Host names are compared as written, we don't resolve them: `localhost` and
/// `127.0.0.1` count as two databases.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DbIdentity {
    db_type: String,
    host: String,
    port: u16,
    db_name: String,
}

impl DbIdentity {
    /// The database `ds` points at. A datasource without `port` gets its backend's
    /// default port, because that's the one it connects to.
    pub fn of(ds: &DatasourceConfig) -> Self {
        Self {
            db_type: format!("{:?}", ds.get_db_type()),
            host: ds.properties.host.to_lowercase(),
            port: ds.get_port_or_default_by_db(),
            db_name: ds.properties.db_name.clone(),
        }
    }
}

/// One datasource to migrate.
pub struct Target<'a> {
    pub datasource: &'a str,
    pub conn: &'a DatabaseConnector,
    pub settings: MigrationsConfig,
    /// The database behind `conn`, to sort the locks ([`DbIdentity::of`]).
    pub identity: DbIdentity,
}

/// The datasources in `canyon.toml` with migrations enabled, in their order.
///
/// # Errors
/// [`MigrationError::Config`] for an enabled datasource with no name, with a name longer
/// than the history table can store, with no connection, or that points at the same
/// database as an earlier one (each one would wait for the other's lock).
pub(super) fn configured_targets(
    canyon: &'static Canyon,
) -> Result<Vec<Target<'static>>, MigrationError> {
    enabled_datasources(canyon.datasources())?
        .into_iter()
        .map(|(ds, settings, identity)| {
            let conn = canyon
                .get_connection(&ds.name)
                .map_err(|_| config_error(ds, "the datasource has no connection"))?;
            Ok(Target {
                datasource: &ds.name,
                conn,
                settings,
                identity,
            })
        })
        .collect()
}

/// The datasources with migrations enabled, with their settings and identity, after the
/// checks that don't need a connection.
fn enabled_datasources(
    datasources: &[DatasourceConfig],
) -> Result<Vec<(&DatasourceConfig, MigrationsConfig, DbIdentity)>, MigrationError> {
    let mut enabled: Vec<(&DatasourceConfig, MigrationsConfig, DbIdentity)> = Vec::new();
    for ds in datasources {
        let Some(settings) = ds.migrations_settings() else {
            continue;
        };
        // An empty name would get the connection of the default datasource
        if ds.name.is_empty() {
            return Err(config_error(ds, "the datasource has no name"));
        }
        if ds.name.chars().count() > DATASOURCE_MAX_LEN {
            return Err(config_error(
                ds,
                &format!(
                    "the datasource name is longer than {DATASOURCE_MAX_LEN} characters, \
                     the migration history can't store it"
                ),
            ));
        }
        let identity = DbIdentity::of(ds);
        let seen = enabled.iter().map(|(d, _, i)| (d.name.as_str(), i));
        if let Some(first) = first_with(seen, &identity) {
            return Err(config_error(
                ds,
                &format!("points at the same database as `{first}`"),
            ));
        }
        enabled.push((ds, settings, identity));
    }
    Ok(enabled)
}

fn config_error(ds: &DatasourceConfig, detail: &str) -> MigrationError {
    MigrationError::Config {
        datasource: ds.name.clone(),
        detail: detail.to_owned(),
    }
}

fn first_with<'n, 'i>(
    mut seen: impl Iterator<Item = (&'n str, &'i DbIdentity)>,
    identity: &DbIdentity,
) -> Option<&'n str> {
    seen.find(|(_, i)| *i == identity).map(|(name, _)| name)
}

/// The indices of the targets, in the order we take their locks: sorted by database
/// identity, so two runs over the same databases never end up waiting for each other.
/// Equal or unknown identities keep the configured order.
pub(super) fn lock_order(targets: &[Target<'_>]) -> Vec<usize> {
    order_of(&targets.iter().map(|t| &t.identity).collect::<Vec<_>>())
}

fn order_of(identities: &[&DbIdentity]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..identities.len()).collect();
    order.sort_by(|&a, &b| identities[a].cmp(identities[b]));
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(not(feature = "postgres"), not(feature = "mssql"), feature = "mysql"))]
    use canyon_core::connection::datasources::MySQLAuth;
    #[cfg(feature = "postgres")]
    use canyon_core::connection::datasources::PostgresAuth;
    #[cfg(all(not(feature = "postgres"), feature = "mssql"))]
    use canyon_core::connection::datasources::SqlServerAuth;
    use canyon_core::connection::datasources::{
        Auth, DatasourceProperties, Migrations, MigrationsSwitch,
    };

    fn db(host: &str, port: u16, name: &str) -> DbIdentity {
        DbIdentity {
            db_type: "PostgreSql".into(),
            host: host.to_lowercase(),
            port,
            db_name: name.into(),
        }
    }

    #[test]
    fn locks_are_taken_by_database_not_by_configuration() {
        let (b, a, a2) = (db("h", 5432, "b"), db("H", 5432, "a"), db("h", 5432, "a"));
        assert_eq!(order_of(&[&b, &a]), [1, 0]);
        // The same host in other case is the same database, and ties keep the given order
        assert_eq!(a, a2);
        assert_eq!(order_of(&[&a, &b, &a2]), [0, 2, 1]);
        // Unknown identities keep the configured order
        let unknown = DbIdentity::default();
        assert_eq!(order_of(&[&unknown, &unknown]), [0, 1]);
    }

    #[test]
    fn a_second_datasource_on_the_same_database_is_found() {
        let (a, b) = (db("h", 5432, "a"), db("h", 5432, "b"));
        let seen = [("first", &a), ("other", &b)];
        assert_eq!(
            first_with(seen.into_iter(), &db("H", 5432, "a")),
            Some("first")
        );
        assert_eq!(first_with(seen.into_iter(), &db("h", 5433, "a")), None);
        assert_eq!(first_with(seen.into_iter(), &db("h", 5432, "c")), None);
    }

    /// The auth of the first enabled backend, and its default port.
    fn any_auth() -> (Auth, u16) {
        #[cfg(feature = "postgres")]
        return (
            Auth::Postgres(PostgresAuth::Basic {
                username: "u".into(),
                password: "p".into(),
            }),
            5432,
        );
        #[cfg(all(not(feature = "postgres"), feature = "mssql"))]
        return (
            Auth::SqlServer(SqlServerAuth::Basic {
                username: "u".into(),
                password: "p".into(),
            }),
            1433,
        );
        #[cfg(all(not(feature = "postgres"), not(feature = "mssql"), feature = "mysql"))]
        return (
            Auth::MySQL(MySQLAuth::Basic {
                username: "u".into(),
                password: "p".into(),
            }),
            3306,
        );
    }

    fn datasource(name: &str, port: Option<u16>, db_name: &str, enabled: bool) -> DatasourceConfig {
        let switch = if enabled {
            MigrationsSwitch::Enabled
        } else {
            MigrationsSwitch::Disabled
        };
        DatasourceConfig {
            name: name.into(),
            auth: any_auth().0,
            properties: DatasourceProperties {
                host: "localhost".into(),
                port,
                db_name: db_name.into(),
                migrations: Some(Migrations::Simple(switch)),
                pool: Default::default(),
                #[cfg(feature = "mssql")]
                mssql_tls: Default::default(),
            },
        }
    }

    fn names(datasources: &[DatasourceConfig]) -> Result<Vec<String>, String> {
        match enabled_datasources(datasources) {
            Ok(enabled) => Ok(enabled.iter().map(|(ds, ..)| ds.name.clone()).collect()),
            Err(MigrationError::Config { datasource, detail }) => {
                Err(format!("{datasource}: {detail}"))
            }
            Err(other) => Err(format!("not a config error: {other}")),
        }
    }

    #[test]
    fn disabled_and_unconfigured_datasources_are_skipped() {
        let mut unconfigured = datasource("none", None, "c", true);
        unconfigured.properties.migrations = None;
        let all = [
            datasource("a", None, "a", true),
            datasource("off", None, "a", false),
            unconfigured,
            datasource("b", None, "b", true),
        ];
        assert_eq!(names(&all), Ok(vec!["a".to_owned(), "b".to_owned()]));
    }

    #[test]
    fn an_enabled_datasource_without_name_is_refused() {
        let err = names(&[datasource("", None, "a", true)]).expect_err("no name");
        assert!(err.contains("no name"), "{err}");
        // It's disabled, so it doesn't matter
        assert_eq!(names(&[datasource("", None, "a", false)]), Ok(vec![]));
    }

    #[test]
    fn a_name_the_history_cant_store_is_refused() {
        let longest = "n".repeat(DATASOURCE_MAX_LEN);
        assert_eq!(
            names(&[datasource(&longest, None, "a", true)]),
            Ok(vec![longest.clone()])
        );
        let err =
            names(&[datasource(&format!("{longest}n"), None, "a", true)]).expect_err("too long");
        assert!(err.contains("longer than 100"), "{err}");
    }

    #[test]
    fn two_datasources_on_the_same_database_are_refused() {
        let default_port = any_auth().1;
        let err = names(&[
            datasource("first", None, "a", true),
            datasource("second", Some(default_port), "a", true),
        ])
        .expect_err("no port is the default port");
        assert_eq!(err, "second: points at the same database as `first`");
        let err = names(&[
            datasource("first", Some(default_port), "a", true),
            datasource("second", Some(default_port), "a", true),
        ])
        .expect_err("same port");
        assert!(err.starts_with("second:"), "{err}");
        // Another port or another database name is a different database
        let other_port = default_port + 1;
        assert!(
            names(&[
                datasource("first", None, "a", true),
                datasource("second", Some(other_port), "a", true),
                datasource("third", None, "b", true),
            ])
            .is_ok()
        );
        // A disabled datasource doesn't count for the same database
        assert!(
            names(&[
                datasource("off", None, "a", false),
                datasource("on", None, "a", true),
            ])
            .is_ok()
        );
    }

    #[test]
    fn the_identity_uses_the_port_the_datasource_connects_to() {
        let default_port = any_auth().1;
        let implicit = DbIdentity::of(&datasource("a", None, "a", true));
        assert_eq!(implicit.port, default_port);
        assert_eq!(
            implicit,
            DbIdentity::of(&datasource("b", Some(default_port), "a", true))
        );
    }
}
