//! Startup check of the database pool against what PostgreSQL allows.
//!
//! A pool whose maximum is above the server's connection limit works until
//! load makes it grow. Then PostgreSQL refuses the connections past its limit
//! (`sorry, too many clients already`) and requests fail with pool timeouts.
//! The long-running commands read the limits once, as they start, and log a
//! warning that names the setting to change, so the cause is in the log
//! before the failure.
//!
//! The check only warns. A deployment that has run with such a pool keeps
//! starting, and a server whose limits cannot be read is not an error.

use sqlx::PgPool;

/// The settings and catalog values that bound how many connections the
/// connected role can open
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerLimits {
    /// The connected role
    pub role: String,
    /// The connected database
    pub database: String,
    /// Superusers may use every connection and are exempt from the role's and
    /// the database's limits
    pub superuser: bool,
    /// `max_connections`
    pub max_connections: u32,
    /// `superuser_reserved_connections`
    pub superuser_reserved: u32,
    /// `reserved_connections` (PostgreSQL 16 and later) where this role may
    /// not use them, otherwise 0
    pub reserved: u32,
    /// The role's `CONNECTION LIMIT`, if it has one
    pub role_limit: Option<u32>,
    /// The database's `CONNECTION LIMIT`, if it has one
    pub database_limit: Option<u32>,
}

/// How many connections the server allows, and the setting that says so
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowance {
    pub connections: u32,
    /// The limit in the server's own terms, for the log
    pub source: String,
}

impl ServerLimits {
    /// Read the limits that apply to `pool`'s role and database
    pub async fn read(pool: &PgPool) -> sqlx::Result<Self> {
        let row = sqlx::query!(
            r#"
            SELECT current_user::text AS "role!",
                   current_database()::text AS "database!",
                   r.rolsuper AS "superuser!",
                   current_setting('max_connections')::int AS "max_connections!",
                   current_setting('superuser_reserved_connections')::int
                       AS "superuser_reserved!",
                   coalesce(current_setting('reserved_connections', true)::int, 0)
                       AS "reserved!",
                   coalesce(
                       pg_has_role(
                           current_user,
                           to_regrole('pg_use_reserved_connections'),
                           'MEMBER'
                       ),
                       false
                   ) AS "may_use_reserved!",
                   r.rolconnlimit AS "role_limit!",
                   d.datconnlimit AS "database_limit!"
            FROM pg_roles r, pg_database d
            WHERE r.rolname = current_user
              AND d.datname = current_database()
            "#
        )
        .fetch_one(pool)
        .await?;

        // A negative CONNECTION LIMIT means there is none
        let limit = |value: i32| u32::try_from(value).ok();
        let count = |value: i32| u32::try_from(value).unwrap_or(0);
        Ok(Self {
            role: row.role,
            database: row.database,
            superuser: row.superuser,
            max_connections: count(row.max_connections),
            superuser_reserved: count(row.superuser_reserved),
            reserved: if row.may_use_reserved {
                0
            } else {
                count(row.reserved)
            },
            role_limit: limit(row.role_limit),
            database_limit: limit(row.database_limit),
        })
    }

    /// The most connections this role can hold at once: the server's
    /// `max_connections` less what is reserved for others, or the role's or
    /// the database's own limit where that is lower.
    pub fn allowance(&self) -> Allowance {
        if self.superuser {
            return Allowance {
                connections: self.max_connections,
                source: format!("max_connections = {}", self.max_connections),
            };
        }

        let reserved = self.superuser_reserved.saturating_add(self.reserved);
        let mut allowance = Allowance {
            connections: self.max_connections.saturating_sub(reserved),
            source: if reserved == 0 {
                format!("max_connections = {}", self.max_connections)
            } else {
                format!(
                    "max_connections = {}, of which {} are reserved for other roles",
                    self.max_connections, reserved
                )
            },
        };
        if let Some(limit) = self.role_limit.filter(|l| *l < allowance.connections) {
            allowance = Allowance {
                connections: limit,
                source: format!("the role's CONNECTION LIMIT is {limit}"),
            };
        }
        if let Some(limit) = self.database_limit.filter(|l| *l < allowance.connections) {
            allowance = Allowance {
                connections: limit,
                source: format!(
                    "the CONNECTION LIMIT of database \"{}\" is {limit}",
                    self.database
                ),
            };
        }
        allowance
    }

    /// The warning for a process that may open `pool_max` pooled connections
    /// and `outside_pool` more, or `None` if the server allows that many.
    pub fn excess_warning(&self, pool_max: u32, outside_pool: u32) -> Option<String> {
        let allowance = self.allowance();
        let demand = pool_max.saturating_add(outside_pool);
        if demand <= allowance.connections {
            return None;
        }

        let opens = if outside_pool == 0 {
            format!("up to {pool_max} database connections (its pool maximum)")
        } else {
            format!(
                "up to {demand} database connections (a pool maximum of {pool_max}, \
                 and {outside_pool} for commit notifications)"
            )
        };
        let remedy = match allowance.connections.checked_sub(outside_pool) {
            Some(fits) if fits > 0 => format!(
                "Set KRUXIAFLOW_DB_MAX_CONNECTIONS (--db-max-connections) to {fits} or less, \
                 or raise the server's limit"
            ),
            _ => "Raise the server's limit".to_string(),
        };
        Some(format!(
            "This process can open {opens}, but PostgreSQL allows role \"{}\" {} ({}). \
             Under load the pool grows to its maximum, PostgreSQL refuses the connections \
             past its limit, and requests fail with pool timeouts. {remedy}. Other processes \
             and tools that connect to this server need connections out of the same limit.",
            self.role, allowance.connections, allowance.source
        ))
    }
}

/// Warn if this process may open more connections than the server allows its
/// role: `pool`'s maximum, plus `outside_pool` connections the process opens
/// on its own. Never fails; limits that cannot be read are logged at debug
/// level and the check is skipped.
pub async fn warn_if_pool_exceeds_server(pool: &PgPool, outside_pool: u32) {
    let pool_max = pool.options().get_max_connections();
    match ServerLimits::read(pool).await {
        Ok(limits) => {
            if let Some(warning) = limits.excess_warning(pool_max, outside_pool) {
                tracing::warn!(
                    pool_max_connections = pool_max,
                    connections_outside_pool = outside_pool,
                    server_allows = limits.allowance().connections,
                    "{warning}"
                );
            }
        }
        Err(error) => {
            tracing::debug!(
                error = %error,
                "Could not read PostgreSQL's connection limits; pool size not checked against them"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use sqlx::postgres::PgPoolOptions;

    /// A default PostgreSQL server, as a role that is not a superuser sees it
    fn default_server() -> ServerLimits {
        ServerLimits {
            role: "kruxiaflow".to_string(),
            database: "kruxiaflow".to_string(),
            superuser: false,
            max_connections: 100,
            superuser_reserved: 3,
            reserved: 0,
            role_limit: None,
            database_limit: None,
        }
    }

    #[test]
    fn a_superuser_may_use_every_connection() {
        let limits = ServerLimits {
            superuser: true,
            // Neither limit applies to a superuser
            role_limit: Some(5),
            database_limit: Some(5),
            ..default_server()
        };
        let allowance = limits.allowance();
        assert_eq!(allowance.connections, 100);
        assert_eq!(allowance.source, "max_connections = 100");
    }

    #[test]
    fn another_role_may_not_use_the_reserved_connections() {
        let allowance = default_server().allowance();
        assert_eq!(allowance.connections, 97);
        assert_eq!(
            allowance.source,
            "max_connections = 100, of which 3 are reserved for other roles"
        );

        let limits = ServerLimits {
            reserved: 10,
            ..default_server()
        };
        assert_eq!(limits.allowance().connections, 87);
    }

    #[test]
    fn the_lowest_limit_is_the_allowance() {
        let limits = ServerLimits {
            role_limit: Some(40),
            database_limit: Some(60),
            ..default_server()
        };
        let allowance = limits.allowance();
        assert_eq!(allowance.connections, 40);
        assert_eq!(allowance.source, "the role's CONNECTION LIMIT is 40");

        let limits = ServerLimits {
            role_limit: Some(40),
            database_limit: Some(20),
            ..default_server()
        };
        let allowance = limits.allowance();
        assert_eq!(allowance.connections, 20);
        assert_eq!(
            allowance.source,
            "the CONNECTION LIMIT of database \"kruxiaflow\" is 20"
        );

        // A limit above what the server leaves this role changes nothing
        let limits = ServerLimits {
            role_limit: Some(500),
            database_limit: Some(500),
            ..default_server()
        };
        assert_eq!(limits.allowance().connections, 97);
    }

    #[test]
    fn reserved_connections_above_the_maximum_leave_none() {
        let limits = ServerLimits {
            max_connections: 2,
            ..default_server()
        };
        assert_eq!(limits.allowance().connections, 0);
    }

    #[test]
    fn a_pool_the_server_allows_is_not_warned_about() {
        let limits = default_server();
        // 96 pooled and the announcer's one are exactly the 97 allowed
        assert_eq!(limits.excess_warning(96, 1), None);
        assert_eq!(limits.excess_warning(97, 0), None);
        assert_eq!(limits.excess_warning(10, 0), None);
    }

    #[test]
    fn the_defaults_of_serve_exceed_a_default_server() {
        // serve: a pool of 100 and the announcer's connection
        let warning = default_server()
            .excess_warning(100, 1)
            .expect("101 connections against 97");
        assert!(
            warning.contains("up to 101 database connections"),
            "{warning}"
        );
        assert!(warning.contains("a pool maximum of 100"), "{warning}");
        assert!(warning.contains("1 for commit notifications"), "{warning}");
        assert!(
            warning.contains("PostgreSQL allows role \"kruxiaflow\" 97"),
            "{warning}"
        );
        assert!(
            warning.contains("KRUXIAFLOW_DB_MAX_CONNECTIONS (--db-max-connections) to 96 or less"),
            "{warning}"
        );

        // The same for a superuser, who is over by the announcer's connection
        let superuser = ServerLimits {
            superuser: true,
            ..default_server()
        };
        let warning = superuser.excess_warning(100, 1).expect("101 against 100");
        assert!(warning.contains("to 99 or less"), "{warning}");
        assert_eq!(superuser.excess_warning(99, 1), None);
    }

    #[test]
    fn a_pool_alone_is_described_without_the_announcer() {
        let warning = default_server()
            .excess_warning(200, 0)
            .expect("200 connections against 97");
        assert!(
            warning.contains("up to 200 database connections (its pool maximum)"),
            "{warning}"
        );
        assert!(!warning.contains("commit notifications"), "{warning}");
        assert!(warning.contains("to 97 or less"), "{warning}");
    }

    #[test]
    fn no_pool_size_is_suggested_when_none_would_fit() {
        let limits = ServerLimits {
            role_limit: Some(1),
            ..default_server()
        };
        let warning = limits.excess_warning(10, 1).expect("11 against 1");
        assert!(warning.contains("Raise the server's limit."), "{warning}");
        assert!(!warning.contains("or less"), "{warning}");
    }

    #[sqlx::test(migrations = false)]
    #[serial]
    async fn reads_the_limits_of_the_connected_role(pool: PgPool) {
        let limits = ServerLimits::read(&pool).await.unwrap();

        let max_connections: i32 =
            sqlx::query_scalar("SELECT current_setting('max_connections')::int")
                .fetch_one(&pool)
                .await
                .unwrap();
        let (role, database): (String, String) =
            sqlx::query_as("SELECT current_user::text, current_database()::text")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(limits.max_connections, max_connections as u32);
        assert_eq!(limits.role, role);
        assert_eq!(limits.database, database);
        assert!(limits.allowance().connections <= limits.max_connections);
    }

    /// A role that is not a superuser, with its own connection limit, on a
    /// database with one: the limits a hosted PostgreSQL commonly sets.
    #[sqlx::test(migrations = false)]
    #[serial]
    async fn reads_the_limits_of_a_role_that_is_not_a_superuser(pool: PgPool) {
        let database: String = sqlx::query_scalar("SELECT current_database()::text")
            .fetch_one(&pool)
            .await
            .unwrap();
        // Roles belong to the cluster, not the database. The test database's
        // name (`_sqlx_test_<hash of the test's path>`) keeps this one apart
        // from other tests'; it is dropped first in case a run was killed
        // before it could drop it.
        // A role name is cut at 63 bytes and folded to lower case unquoted.
        let suffix: String = database
            .trim_start_matches("_sqlx_test_")
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(40)
            .collect();
        let role = format!("kf_limits_{}", suffix.to_lowercase());
        sqlx::query(&format!("DROP ROLE IF EXISTS {role}"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(&format!(
            "CREATE ROLE {role} LOGIN NOSUPERUSER PASSWORD 'limits' CONNECTION LIMIT 7"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(&format!("ALTER DATABASE \"{database}\" CONNECTION LIMIT 5"))
            .execute(&pool)
            .await
            .unwrap();

        let options = (*pool.connect_options())
            .clone()
            .username(&role)
            .password("limits");
        let read = match PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
        {
            Ok(role_pool) => {
                let read = ServerLimits::read(&role_pool).await;
                role_pool.close().await;
                read
            }
            Err(error) => Err(error),
        };
        // Dropped before anything can panic, so no run leaves the role behind
        sqlx::query(&format!("DROP ROLE {role}"))
            .execute(&pool)
            .await
            .unwrap();

        let limits = read.unwrap();
        assert_eq!(limits.role, role);
        assert!(!limits.superuser);
        assert_eq!(limits.role_limit, Some(7));
        assert_eq!(limits.database_limit, Some(5));
        let allowance = limits.allowance();
        assert_eq!(allowance.connections, 5);
        assert_eq!(
            allowance.source,
            format!("the CONNECTION LIMIT of database \"{database}\" is 5")
        );
        // A pool of 5 and the announcer's connection is one too many
        assert!(limits.excess_warning(5, 1).is_some());
        assert_eq!(limits.excess_warning(4, 1), None);
    }

    #[sqlx::test(migrations = false)]
    #[serial]
    async fn the_check_runs_against_a_live_pool(pool: PgPool) {
        // Whatever the server allows, the check reads it and returns
        warn_if_pool_exceeds_server(&pool, 1).await;
    }
}
