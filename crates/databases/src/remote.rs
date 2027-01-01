//! Short read-only sessions. Each operation has a deadline and drops its
//! socket on cancellation. The desktop handoff never serializes a session.

mod form;
mod login;
mod protocol;
mod read;

use crate::{
    Workspace,
    db::{Browser, Filter, Page},
};
use anyhow::{Result, bail, ensure};
use futures_util::future::{Either, select};
use olo_kit::{Cx, tr};
use sqlx::{
    ConnectOptions, Connection as _, MySqlConnection, PgConnection,
    mysql::{MySqlConnectOptions, MySqlSslMode},
    postgres::{PgConnectOptions, PgSslMode},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zeroize::Zeroizing;

pub(super) use login::{Logins, Saved};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Server {
    Postgres,
    Mysql,
}

struct Settings {
    server: Server,
    host: String,
    port: u16,
    database: String,
    username: Zeroizing<String>,
    sign_in: SignIn,
}

enum SignIn {
    Typed(Zeroizing<String>),
    Saved(login::Saved),
}

#[derive(Clone)]
pub(super) struct Connection(Arc<Settings>);

enum Client {
    Pg(PgConnection),
    My(MySqlConnection),
}

impl Connection {
    pub(super) fn label(&self) -> String {
        let engine = if self.0.server == Server::Postgres { "PostgreSQL" } else { "MySQL" };
        format!("{engine} · {} · {}", self.0.database, self.0.host)
    }

    pub(super) fn saved_login(&self) -> Option<Saved> {
        match &self.0.sign_in {
            SignIn::Typed(_) => None,
            SignIn::Saved(saved) => Some(saved.clone()),
        }
    }

    fn live(&self) -> bool {
        match &self.0.sign_in {
            SignIn::Typed(_) => true,
            SignIn::Saved(saved) => saved.live(),
        }
    }

    async fn start(&self, password: Zeroizing<String>) -> Result<Client> {
        let s = &self.0;
        let failed = |_| anyhow::anyhow!("The secure connection failed. Check the server name, certificate and sign-in details.");
        match s.server {
            Server::Postgres => {
                let options = PgConnectOptions::new_without_pgpass()
                    .host(&s.host)
                    .port(s.port)
                    .database(&s.database)
                    .username(&s.username)
                    .password(&password)
                    .application_name("Olo Databases")
                    .statement_cache_capacity(0)
                    .ssl_mode(PgSslMode::VerifyFull)
                    .disable_statement_logging();
                drop(password);
                let mut pg = PgConnection::connect_with(&options).await.map_err(failed)?;
                drop(options);
                sqlx::query("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY").execute(&mut pg).await?;
                sqlx::query("SET LOCAL statement_timeout = '8s'").execute(&mut pg).await?;
                sqlx::query("SET LOCAL lock_timeout = '2s'").execute(&mut pg).await?;
                sqlx::query("SET LOCAL search_path TO pg_catalog, public").execute(&mut pg).await?;
                Ok(Client::Pg(pg))
            }
            Server::Mysql => {
                let options = MySqlConnectOptions::new()
                    .host(&s.host)
                    .port(s.port)
                    .database(&s.database)
                    .username(&s.username)
                    .password(&password)
                    .statement_cache_capacity(0)
                    .ssl_mode(MySqlSslMode::VerifyIdentity)
                    .disable_statement_logging();
                drop(password);
                let mut mysql = MySqlConnection::connect_with(&options).await.map_err(failed)?;
                drop(options);
                sqlx::query("SET SESSION MAX_EXECUTION_TIME=8000").execute(&mut mysql).await?;
                // MySQL rejects START TRANSACTION in a prepared statement
                // (ER_UNSUPPORTED_PS). Only this fixed command uses text
                // protocol. Keep queries and filter bindings prepared.
                sqlx::raw_sql("START TRANSACTION READ ONLY").execute(&mut mysql).await?;
                Ok(Client::My(mysql))
            }
        }
    }

    fn execute<T>(&self, stop: &AtomicBool, operation: impl AsyncFnOnce(&mut Client) -> Result<T>) -> Result<T> {
        if stop.load(Ordering::Relaxed) {
            bail!("Stopped.");
        }
        if self.0.server == Server::Postgres {
            // sqlx imports these settings implicitly. A desktop dialog must
            // never send a shell’s client key or use another server address.
            ensure!(
                !["PGHOSTADDR", "PGSSLCERT", "PGSSLKEY", "PGSSLROOTCERT", "PGOPTIONS"].iter().any(|key| std::env::var_os(key).is_some()),
                "PostgreSQL environment settings override this connection. Remove the overrides before connecting."
            );
        }
        // Waiting for a person in Passwords is separate from the time
        // the database server has to respond.
        let password = match &self.0.sign_in {
            SignIn::Typed(value) => value.clone(),
            SignIn::Saved(saved) => saved.password(&self.0, stop)?,
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let result = runtime.block_on(async {
            let cancelled = async {
                while !stop.load(Ordering::Acquire) && self.live() {
                    tokio::time::sleep(Duration::from_millis(32)).await;
                }
            };
            let request = tokio::time::timeout(Duration::from_secs(16), async move {
                ensure!(!stop.load(Ordering::Acquire), "Stopped.");
                ensure!(self.live(), tr!("This permission changed. Review it again."));
                let mut client = self.start(password).await?;
                ensure!(self.live(), tr!("This permission changed. Review it again."));
                let result = operation(&mut client).await?;
                client.end().await?;
                Ok(result)
            });
            match select(Box::pin(request), Box::pin(cancelled)).await {
                Either::Right(_) => bail!("Stopped."),
                Either::Left((Err(_), _)) => bail!("The database server took too long to respond."),
                Either::Left((Ok(value), _)) => value,
            }
        });
        runtime.shutdown_background();
        ensure!(self.live(), tr!("This permission changed. Review it again."));
        // A server may echo arbitrary SQL, credentials or user data in an error.
        result.map_err(|e| if e.is::<sqlx::Error>() { anyhow::anyhow!("The server could not complete this read-only request.") } else { e })
    }

    pub(super) fn browse(&self, name: &str, offset: usize, filter: &Filter, stop: &Arc<AtomicBool>) -> Result<Browser> {
        self.execute(stop, async |client| client.browse(self.label(), name, offset, filter).await)
    }

    pub(super) fn query(&self, sql: &str, offset: usize, stop: &Arc<AtomicBool>) -> Result<Page> {
        let statement = protocol::checked(sql, self.0.server)?;
        let sql = format!("SELECT * FROM ({statement}) AS olo_result LIMIT {} OFFSET {offset}", crate::db::PAGE + 1);
        self.execute(stop, async move |client| client.page(sql, vec![], offset).await)
    }
}

impl Client {
    fn engine(&self) -> Server {
        if matches!(self, Self::Pg(_)) { Server::Postgres } else { Server::Mysql }
    }

    async fn end(self) -> Result<()> {
        match self {
            Self::Pg(mut pg) => {
                sqlx::query("ROLLBACK").execute(&mut pg).await?;
                pg.close().await?;
            }
            Self::My(mut mysql) => {
                sqlx::query("ROLLBACK").execute(&mut mysql).await?;
                mysql.close().await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
