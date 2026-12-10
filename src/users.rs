//! The commands for a person: sign in, who am I, sign out, and the home view.

use std::borrow::Cow;
use std::io::IsTerminal;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::api::Client;
use crate::cli::{Cli, Command, OutpostAction};
use crate::connect;
use crate::login_poll::{Pacing, Poll, PollSource, retry_transient, wait_for_approval};
use crate::models::LoginTokens;
use crate::output::{CliError, EXIT_AUTH, emit};
use crate::state::{SessionTokens, UserSession, clear_session, load_session, lock_connection};
use crate::toolchain;
use crate::update;

const DEFAULT_URL: &str = "https://app.archee.studio";
/// How long a sign-in may wait for the person to approve it in the browser.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(600);

/// The server to talk to: `ARCHEE_URL`, else the stored sign-in's, else the default.
pub(crate) fn base_url(session: &UserSession) -> Cow<'_, str> {
    env_value("ARCHEE_URL").map_or_else(
        || Cow::Borrowed(session.url.as_deref().unwrap_or(DEFAULT_URL)),
        Cow::Owned,
    )
}

/// An access token from `ARCHEE_TOKEN`; there is no flag, since arguments show in `ps`.
pub(crate) fn env_token() -> Option<String> {
    env_value("ARCHEE_TOKEN")
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn expires(tokens: LoginTokens) -> SessionTokens {
    SessionTokens {
        expires_at: unix_time().saturating_add(tokens.expires_in),
        tokens,
    }
}

pub(crate) async fn access_token(url: &str) -> Result<Option<String>, CliError> {
    if let Some(token) = env_token() {
        return Ok(Some(token));
    }
    let _lock = lock_connection().await?;
    let mut session = load_session()?;
    let Some(stored) = session.load_tokens(url)? else {
        return Ok(None);
    };
    if stored.expires_at > unix_time().saturating_add(15) {
        return Ok(Some(stored.tokens.access_token));
    }
    let refreshed = Client::new(url, None)?
        .refresh(&stored.tokens.refresh_token)
        .await?;
    let access = refreshed.access_token.clone();
    session.store_tokens(url, expires(refreshed))?;
    Ok(Some(access))
}

async fn signed_in(session: &UserSession) -> Result<Client, CliError> {
    let url = base_url(session);
    let token = access_token(&url).await?.ok_or_else(|| {
        CliError::new("unauthorized", "you are not signed in")
            .next("archee login")
            .exit(EXIT_AUTH)
    })?;
    Client::new(&url, Some(&token))
}

/// Read-only home view; it makes no network call.
pub(crate) fn home(cli: &Cli) -> Result<(), CliError> {
    let session = load_session()?;
    let url = base_url(&session);
    let signed = env_token().is_some() || session.stored.is_some();
    let next = if signed {
        "archee connect FOLDER"
    } else {
        "archee login"
    };
    let text = format!(
        "archee {}\nserver {url}\nsigned in: {}\nnext: {next}",
        crate::api::CLI_VERSION,
        if signed { "yes" } else { "no" },
    );
    #[derive(serde::Serialize)]
    struct Home<'a> {
        url: &'a str,
        signed_in: bool,
    }
    let data = Home {
        url: &url,
        signed_in: signed,
    };
    emit(cli.output_format(), &data, &text)
}

/// The real server as a poll source.
struct ServerPoll<'a> {
    client: &'a Client,
    device_code: &'a str,
}

impl PollSource for ServerPoll<'_> {
    async fn poll(&self) -> Poll {
        Poll::from_reply(self.client.login_poll(self.device_code).await)
    }
}

/// A device-code sign-in: prints the code and URL, polls, and returns the token unsaved.
pub(crate) async fn device_token(url: &str) -> Result<LoginTokens, CliError> {
    let client = Client::new(url, None)?;
    let started = client.login_start().await?;
    eprintln!("Open {}", started.verification_uri_complete);
    eprintln!("and check that it shows this code: {}", started.user_code);
    if std::io::stdout().is_terminal() {
        open_browser(&started.verification_uri_complete);
    }
    let source = ServerPoll {
        client: &client,
        device_code: &started.device_code,
    };
    let wait = wait_for_approval(&source, Pacing::new(started.interval));
    tokio::time::timeout(SIGN_IN_TIMEOUT, wait)
        .await
        .map_err(|_elapsed| {
            CliError::new("timeout", "the sign-in was not approved in time").next("archee login")
        })?
}

async fn login(cli: &Cli) -> Result<(), CliError> {
    let session = load_session()?;
    let url = base_url(&session);
    let user = if let Some(token) = env_token() {
        let client = Client::new(&url, Some(&token))?;
        retry_transient(|| client.me()).await?
    } else {
        let tokens = device_token(&url).await?;
        let client = Client::new(&url, Some(&tokens.access_token))?;
        let user = retry_transient(|| client.me()).await?;
        let _lock = lock_connection().await?;
        load_session()?.store_tokens(&url, expires(tokens))?;
        user
    };
    emit(
        cli.output_format(),
        &user,
        &format!("signed in as {} <{}>", user.name, user.email),
    )
}

/// A convenience only: the URL is already printed, so a failure to open changes nothing.
/// The server names it, so only a web link reaches the system's opener.
fn open_browser(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _spawned = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

async fn logout(cli: &Cli) -> Result<(), CliError> {
    let _lock = lock_connection().await?;
    let mut session = load_session()?;
    let url = session
        .url
        .clone()
        .unwrap_or_else(|| base_url(&session).into_owned());
    if let Some(stored) = session.load_tokens(&url)? {
        Client::new(&url, None)?
            .logout(&stored.tokens.refresh_token)
            .await
            .map_err(|error| {
                let mut failure = CliError::from(error);
                failure.next = Some("run `archee logout` again to end this sign-in".to_owned());
                failure
            })?;
    }
    clear_session(&url)?;
    #[derive(serde::Serialize)]
    struct Logout {
        signed_in: bool,
    }
    emit(
        cli.output_format(),
        &Logout { signed_in: false },
        "signed out",
    )
}

pub(crate) async fn dispatch(cli: &Cli, command: &Command) -> Result<(), CliError> {
    match command {
        Command::Login => login(cli).await,
        Command::Logout => logout(cli).await,
        Command::Whoami => {
            let user = signed_in(&load_session()?).await?.me().await?;
            emit(
                cli.output_format(),
                &user,
                &format!("{} <{}>", user.name, user.email),
            )
        }
        Command::Connect { folder, name } => connect::connect(folder, name.as_deref()).await,
        Command::Outpost { action } => match action {
            OutpostAction::Serve { folder, name } => {
                connect::connect(folder, name.as_deref()).await
            }
            OutpostAction::Install => toolchain::install(cli).await,
            OutpostAction::Doctor => toolchain::doctor(cli).await,
        },
        Command::Update => update::run(cli).await,
    }
}
