//! `wisprcheap-server`: run the sync server, create the admin account, back up the database.

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use wisprcheap_server::{AppState, Config, Db, app, auth, db, web};

#[derive(Parser)]
#[command(
    name = "wisprcheap-server",
    version,
    about = "Self-hostable sync server for wisprcheap. Configured with WCS_* environment variables."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Serve,
    /// Manage accounts.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// Consistent copy of the database into <data dir>/backups (keeps the last 7).
    Backup {
        /// Target directory (default: <data dir>/backups).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Create an admin account (asks for the password).
    Create {
        username: String,
        /// Read the password from standard input instead of asking.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Rename an account (its devices, sessions and data are kept).
    Rename { username: String, new_username: String },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("WCS_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let config = Config::from_env()?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(config),
        Command::Admin { command: AdminCommand::Create { username, password_stdin } } => {
            create_admin(&config, &username, password_stdin)
        }
        Command::Admin { command: AdminCommand::Rename { username, new_username } } => {
            rename_user(&config, &username, &new_username)
        }
        Command::Backup { dir } => backup(&config, dir),
    }
}

fn rename_user(config: &Config, username: &str, new_username: &str) -> Result<()> {
    let database = Db::open(&config.db_path())?;
    let conn = database.lock();
    let id = db::rename_user(&conn, username, new_username)?;
    db::audit(&conn, Some(&id), None, "user_renamed", Some(&format!("{username} → {new_username}")), "cli");
    println!("{username} is now {new_username}.");
    Ok(())
}

fn serve(config: Config) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let db = Db::open(&config.db_path())?;
        let bind = config.bind;
        let state = AppState::new(config, db);
        if let Some(token) = web::new_setup_token(&state)? {
            tracing::warn!(
                "No account yet. Create the admin account at {}/setup?token={token} (or run `wisprcheap-server admin create <username>`).",
                state.config.public_url
            );
        }
        let cleanup_state = state.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = cleanup_state.blocking(wisprcheap_server::maintenance::cleanup).await.and_then(|r| r) { tracing::error!("cleanup failed: {e:#}"); }
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
        if std::env::var("WCS_BACKUP_DAILY").is_ok_and(|v| v == "1") {
            let s = state.clone();
            tokio::spawn(async move {
                use wisprcheap_server::maintenance::{backup, until_daily_backup};
                let dir = s.config.data_dir.join("backups");
                loop {
                    tokio::time::sleep(until_daily_backup(&dir)).await;
                    let target = dir.clone();
                    let done = s.blocking(move |s| backup(&s.db, &target)).await.and_then(|r| r);
                    // Never spin: after a failure, or if the new file's date can't be read, wait an hour.
                    if let Err(e) = &done {
                        tracing::error!("daily backup failed: {e:#}");
                    }
                    if done.is_err() || until_daily_backup(&dir).is_zero() {
                        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    }
                }
            });
        }
        let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("binding {bind}"))?;
        tracing::info!("wisprcheap-server {} listening on {bind}, public URL {}", wisprcheap_server::VERSION, state.config.public_url);
        axum::serve(listener, app(state).into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(shutdown_signal())
            .await?;
        Ok(())
    })
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutting down");
}

fn create_admin(config: &Config, username: &str, password_stdin: bool) -> Result<()> {
    auth::check_username(username).map_err(anyhow::Error::msg)?;
    let password = if password_stdin {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text.trim_end_matches(['\r', '\n']).to_string()
    } else {
        let first = rpassword::prompt_password(format!("Password for {username}: "))?;
        let again = rpassword::prompt_password("Again: ")?;
        if first != again {
            bail!("the passwords differ");
        }
        first
    };
    auth::check_password_rules(username, &password).map_err(anyhow::Error::msg)?;
    let database = Db::open(&config.db_path())?;
    let conn = database.lock();
    if db::user_by_name(&conn, username)?.is_some() {
        bail!("user {username} already exists");
    }
    let id = db::create_user(&conn, username, &auth::hash_password(&password)?, true)?;
    db::meta_delete(&conn, "setup_token_hash")?;
    db::audit(&conn, Some(&id), None, "admin_created", Some(username), "cli");
    println!("Admin {username} created. Log in at {}/login", config.public_url);
    Ok(())
}

fn backup(config: &Config, dir: Option<PathBuf>) -> Result<()> {
    let database = Db::open(&config.db_path())?;
    let target =
        wisprcheap_server::maintenance::backup(&database, &dir.unwrap_or_else(|| config.data_dir.join("backups")))?;
    println!("{}", target.display());
    Ok(())
}
