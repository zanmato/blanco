//! Internal SSH tunnel management
//! This module provides SSH tunneling functionality that is internal to the database crate

use anyhow::Result;
use russh::client as russh_client;
use russh::client::AuthResult;
use russh::client::{Config as SshConfig, Handle as SshHandle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::client::AgentClient;
use russh::keys::{check_known_hosts_path, load_secret_key, HashAlg, PrivateKeyWithHashAlg};
use russh::{MethodKind, MethodSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use crate::secret_prompt::{SecretPrompt, SshChallengeRequest};

use crate::ssh_config::{parse_jump_hosts, SshConfig as SshConfigFile};
use std::time::Instant;
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;

/// SSH tunnel configuration
#[derive(Debug, Clone)]
pub struct SshTunnelConfig {
    pub ssh_host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    pub ssh_password: Option<String>,
    pub ssh_private_key_path: Option<String>,
    pub ssh_private_key_password: Option<String>,
    /// Jump hosts in `ProxyJump` form (`user@bastion:22, other`), `none` for
    /// a direct connection, or `None` to take `ProxyJump` from
    /// `~/.ssh/config`.
    pub jump_hosts: Option<String>,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_port: u16,
    /// Who answers what an SSH host asks during keyboard-interactive
    /// authentication beyond the password, such as a one-time code.
    pub challenge: Option<SshChallengeResponder>,
}

/// The prompt that answers an SSH host's keyboard-interactive questions, and
/// the connection it asks them for.
#[derive(Clone)]
pub struct SshChallengeResponder {
    pub prompt: Arc<dyn SecretPrompt>,
    pub connection_id: i64,
    pub connection_name: String,
}

impl std::fmt::Debug for SshChallengeResponder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshChallengeResponder")
            .field("connection_id", &self.connection_id)
            .field("connection_name", &self.connection_name)
            .finish_non_exhaustive()
    }
}

/// One SSH server on the way to the database host: the jump hosts in order,
/// then the SSH host itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshHop {
    /// The address connected to, after `HostName` from the ssh config.
    pub host: String,
    pub port: u16,
    pub user: String,
    /// `IdentityFile`s from the ssh config for this host.
    pub identity_files: Vec<PathBuf>,
}

impl std::fmt::Display for SshHop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}:{}", self.user, self.host, self.port)
    }
}

/// The hops a tunnel goes through, resolving aliases, users, ports and
/// identity files with `ssh_config`. A port of 22 counts as not set, so a
/// `Port` from the config wins over the dialog's default.
pub fn plan_hops(
    config: &SshTunnelConfig,
    ssh_config: &SshConfigFile,
    local_user: &str,
) -> Result<Vec<SshHop>> {
    let target = ssh_config.resolve(&config.ssh_host);
    let jumps = match config
        .jump_hosts
        .as_deref()
        .filter(|jumps| !jumps.trim().is_empty())
        .or(target.proxy_jump.as_deref())
    {
        Some(jumps) => parse_jump_hosts(jumps).map_err(anyhow::Error::msg)?,
        None => Vec::new(),
    };
    let mut hops: Vec<SshHop> = jumps
        .into_iter()
        .map(|jump| {
            let resolved = ssh_config.resolve(&jump.host);
            SshHop {
                host: resolved.host_name.unwrap_or(jump.host),
                port: jump.port.or(resolved.port).unwrap_or(22),
                user: jump
                    .user
                    .or(resolved.user)
                    .unwrap_or_else(|| local_user.to_string()),
                identity_files: resolved.identity_files,
            }
        })
        .collect();
    let user = Some(config.ssh_user.trim())
        .filter(|user| !user.is_empty())
        .map(str::to_string)
        .or(target.user)
        .unwrap_or_else(|| local_user.to_string());
    hops.push(SshHop {
        host: target.host_name.unwrap_or_else(|| config.ssh_host.clone()),
        port: match config.ssh_port {
            22 => target.port.unwrap_or(22),
            port => port,
        },
        user,
        identity_files: target.identity_files,
    });
    Ok(hops)
}

/// The keys OpenSSH tries when nothing names one.
fn default_identity_files() -> Vec<PathBuf> {
    let Some(ssh_dir) = dirs::home_dir().map(|home| home.join(".ssh")) else {
        return Vec::new();
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| ssh_dir.join(name))
        .collect()
}

fn local_user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "root".to_string())
}

/// Why an SSH host did not let the tunnel in. `secret_prompt::rejected_secret`
/// reads it to tell which secret asking for could help, so the decision does
/// not depend on the wording of the message, which is translated.
#[derive(Debug)]
pub(crate) enum SshAuthenticationError {
    /// The key chosen for the connection did not load, which a passphrase
    /// fixes.
    KeyNotLoaded { path: String, error: String },
    /// No key, agent or password was available.
    NothingToTry { hop: String },
    /// The SSH host refused everything offered.
    Refused {
        hop: String,
        tried: Vec<String>,
        tried_password: bool,
    },
    /// The SSH host hung up, most likely after too many attempts.
    Closed {
        hop: String,
        error: String,
        tried: Vec<String>,
        tried_password: bool,
    },
    /// The user dismissed a question the SSH host asked.
    ChallengeCancelled { hop: String, prompt: String },
}

impl std::fmt::Display for SshAuthenticationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::KeyNotLoaded { path, error } => {
                t!("database.ssh_key_not_loaded", path = path, error = error)
            }
            Self::NothingToTry { hop } => t!("database.ssh_nothing_to_try", hop = hop),
            Self::Refused { hop, tried, .. } => {
                t!("database.ssh_refused", hop = hop, tried = tried.join(", "))
            }
            Self::Closed {
                hop, error, tried, ..
            } => t!(
                "database.ssh_closed",
                hop = hop,
                error = error,
                tried = tried.join(", ")
            ),
            Self::ChallengeCancelled { hop, prompt } => t!(
                "database.ssh_challenge_cancelled",
                hop = hop,
                prompt = prompt
            ),
        };
        f.write_str(&message)
    }
}

impl std::error::Error for SshAuthenticationError {}

/// A network step of opening the tunnel, bounded by the connect timeout.
/// Each step is bounded on its own so that a person answering a question the
/// host asks is not hurried by it.
async fn within<F: Future>(step: F) -> Result<F::Output> {
    let timeout = blanco_core::connect_timeout();
    tokio::time::timeout(timeout, step).await.map_err(|_| {
        anyhow::anyhow!(t!(
            "database.ssh_tunnel_timed_out",
            seconds = timeout.as_secs()
        ))
    })
}

/// What one hop's authentication has tried and what the host still accepts.
struct Authentication<'a> {
    hop: &'a SshHop,
    tried: Vec<String>,
    tried_password: bool,
    /// The methods the host named in its last refusal.
    methods: MethodSet,
    /// How many methods the host accepted while wanting more, as an
    /// `AuthenticationMethods` list of two or more makes it.
    partial_successes: usize,
}

impl Authentication<'_> {
    fn allows(&self, method: MethodKind) -> bool {
        self.methods.contains(&method)
    }

    /// Note the host's answer, true once it let the hop in.
    fn accepted(&mut self, result: AuthResult) -> bool {
        match result {
            AuthResult::Success => true,
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                self.methods = remaining_methods;
                if partial_success {
                    self.partial_successes += 1;
                }
                false
            }
        }
    }

    /// The host hangs up once its attempts are used up, which surfaces as a
    /// send error on the next one.
    fn closed(&self, error: impl std::fmt::Display) -> anyhow::Error {
        anyhow::Error::new(SshAuthenticationError::Closed {
            hop: self.hop.to_string(),
            error: error.to_string(),
            tried: self.tried.clone(),
            tried_password: self.tried_password,
        })
    }
}

/// Authenticate `hop`, trying in turn what the connection itself names (the
/// key chosen in the dialog, then the password, which is only offered to the
/// SSH host itself), then the hop's `IdentityFile`s (or the default keys),
/// the SSH agent's keys, and last keyboard-interactive questions for the user.
///
/// The order matters because a server allows only a few attempts. An agent
/// can hold more keys than that, so everything named for this host goes
/// first, and among the agent's keys the ones that belong to an identity
/// file lead, as in OpenSSH. Only methods the host accepts are tried, which
/// it says in answer to the `none` method and to every refusal. A host that
/// wants a key and then a password or a code accepts the key as a partial
/// success, and the methods it names next are tried after it.
async fn authenticate(
    session: &mut SshHandle<SshClientHandler>,
    hop: &SshHop,
    config: &SshTunnelConfig,
    is_target: bool,
) -> Result<()> {
    let user = hop.user.as_str();
    let mut auth = Authentication {
        hop,
        tried: Vec::new(),
        tried_password: false,
        methods: MethodSet::empty(),
        partial_successes: 0,
    };
    match within(session.authenticate_none(user)).await? {
        Ok(result) => {
            if auth.accepted(result) {
                return Ok(());
            }
        }
        Err(error) => return Err(auth.closed(error)),
    }
    let password = config.ssh_password.as_deref().filter(|_| is_target);
    // An RSA key signs with SHA-2 unless the host says it only takes SHA-1.
    // A host that does not say is most likely a recent OpenSSH.
    let rsa_hash = match session.best_supported_rsa_hash().await {
        Ok(Some(hash)) => hash,
        Ok(None) | Err(_) => Some(HashAlg::Sha512),
    };

    let mut offered_keys = false;
    // Each round tries what the host accepts. A partial success in it calls
    // for another round with the methods the host names next.
    for _round in 0..3 {
        let partial_successes = auth.partial_successes;
        let mut asked_keyboard_interactive = false;

        if !offered_keys && auth.allows(MethodKind::PublicKey) {
            if let Some(path) = &config.ssh_private_key_path {
                match load_secret_key(path, config.ssh_private_key_password.as_deref()) {
                    Ok(key) => {
                        auth.tried.push(path.clone());
                        let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
                        match within(session.authenticate_publickey(user, key)).await? {
                            Ok(result) => {
                                if auth.accepted(result) {
                                    return Ok(());
                                }
                            }
                            Err(error) => return Err(auth.closed(error)),
                        }
                    }
                    Err(error) if is_target => {
                        return Err(SshAuthenticationError::KeyNotLoaded {
                            path: path.clone(),
                            error: error.to_string(),
                        }
                        .into());
                    }
                    // The key may be meant for the SSH host alone, so a jump
                    // host carries on without it, but says so if nothing else
                    // works.
                    Err(error) => auth.tried.push(
                        t!("database.ssh_key_skipped", path = path, error = error).into_owned(),
                    ),
                }
            }
        }

        if let Some(password) = password {
            if auth.allows(MethodKind::Password) {
                auth.tried
                    .push(t!("database.ssh_tried_password").into_owned());
                auth.tried_password = true;
                match within(session.authenticate_password(user, password)).await? {
                    Ok(result) => {
                        if auth.accepted(result) {
                            return Ok(());
                        }
                    }
                    Err(error) => return Err(auth.closed(error)),
                }
            } else if auth.allows(MethodKind::KeyboardInteractive) {
                // A host that turned plain password authentication off often
                // asks for the same password through keyboard-interactive.
                asked_keyboard_interactive = true;
                let result =
                    keyboard_interactive(session, &mut auth, Some(password), config).await?;
                if auth.accepted(result) {
                    return Ok(());
                }
            }
        }

        if !offered_keys && auth.allows(MethodKind::PublicKey) {
            offered_keys = true;
            if offer_other_keys(session, &mut auth, config, rsa_hash).await? {
                return Ok(());
            }
        }

        let can_answer = config
            .challenge
            .as_ref()
            .is_some_and(|challenge| challenge.prompt.is_interactive());
        if !asked_keyboard_interactive
            && is_target
            && can_answer
            && auth.allows(MethodKind::KeyboardInteractive)
        {
            let result = keyboard_interactive(session, &mut auth, password, config).await?;
            if auth.accepted(result) {
                return Ok(());
            }
        }

        if auth.partial_successes == partial_successes {
            break;
        }
    }

    if auth.tried.is_empty() {
        return Err(SshAuthenticationError::NothingToTry {
            hop: hop.to_string(),
        }
        .into());
    }
    Err(SshAuthenticationError::Refused {
        hop: hop.to_string(),
        tried: auth.tried,
        tried_password: auth.tried_password,
    }
    .into())
}

#[cfg(unix)]
async fn connect_agent() -> Result<AgentClient<tokio::net::UnixStream>, russh::keys::Error> {
    AgentClient::connect_env().await
}

/// OpenSSH's agent on Windows listens on a named pipe rather than on the
/// socket `SSH_AUTH_SOCK` names, which russh reads on Unix alone.
#[cfg(windows)]
async fn connect_agent(
) -> Result<AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>, russh::keys::Error> {
    AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await
}

/// Offer the hop's `IdentityFile`s (or the default keys) and then the SSH
/// agent's keys, true once one let the hop in.
async fn offer_other_keys(
    session: &mut SshHandle<SshClientHandler>,
    auth: &mut Authentication<'_>,
    config: &SshTunnelConfig,
    rsa_hash: Option<HashAlg>,
) -> Result<bool> {
    let user = auth.hop.user.as_str();
    let explicit = config.ssh_private_key_path.as_deref().map(PathBuf::from);
    let identity_files: Vec<PathBuf> = if auth.hop.identity_files.is_empty() {
        default_identity_files()
    } else {
        auth.hop.identity_files.clone()
    }
    .into_iter()
    .filter(|file| file.exists() && Some(file) != explicit.as_ref())
    .collect();
    // A key the agent holds is usually encrypted on disk, so it is left to
    // the agent below; its public half says which agent key that is.
    let mut agent_first = Vec::new();
    for file in &identity_files {
        if !auth.allows(MethodKind::PublicKey) {
            return Ok(false);
        }
        match load_secret_key(file, config.ssh_private_key_password.as_deref()) {
            Ok(key) => {
                auth.tried.push(file.display().to_string());
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
                match within(session.authenticate_publickey(user, key)).await? {
                    Ok(result) => {
                        if auth.accepted(result) {
                            return Ok(true);
                        }
                    }
                    Err(error) => return Err(auth.closed(error)),
                }
            }
            Err(error) => {
                let mut public_file = file.clone().into_os_string();
                public_file.push(".pub");
                match russh::keys::load_public_key(&public_file) {
                    Ok(public_key) => agent_first.push(public_key),
                    Err(_) => auth.tried.push(
                        t!(
                            "database.ssh_key_skipped",
                            path = file.display(),
                            error = error
                        )
                        .into_owned(),
                    ),
                }
            }
        }
    }

    let Ok(Ok(mut agent)) = within(connect_agent()).await else {
        return Ok(false);
    };
    let mut identities = within(agent.request_identities())
        .await?
        .unwrap_or_default();
    identities.sort_by_key(|identity| !agent_first.contains(&identity.public_key()));
    let count = identities.len();
    if count > 0 {
        auth.tried
            .push(t!("database.ssh_agent_keys", count = count).into_owned());
    }
    for identity in identities {
        if !auth.allows(MethodKind::PublicKey) {
            return Ok(false);
        }
        let key = identity.public_key().into_owned();
        match within(session.authenticate_publickey_with(user, key, rsa_hash, &mut agent)).await? {
            Ok(result) => {
                if auth.accepted(result) {
                    return Ok(true);
                }
            }
            // The agent could not sign with this key; the next may work.
            Err(russh::AgentAuthError::Key(_)) => {}
            Err(russh::AgentAuthError::Send(error)) => return Err(auth.closed(error)),
        }
    }
    Ok(false)
}

/// Answer the host's keyboard-interactive questions: a question about the
/// password with the connection's password, once, and anything else, such
/// as a one-time code, by asking the user.
async fn keyboard_interactive(
    session: &mut SshHandle<SshClientHandler>,
    auth: &mut Authentication<'_>,
    mut password: Option<&str>,
    config: &SshTunnelConfig,
) -> Result<AuthResult> {
    auth.tried
        .push(t!("database.ssh_tried_keyboard_interactive").into_owned());
    let user = auth.hop.user.as_str();
    let mut response =
        match within(session.authenticate_keyboard_interactive_start(user, None)).await? {
            Ok(response) => response,
            Err(error) => return Err(auth.closed(error)),
        };
    loop {
        let (name, instructions, prompts) = match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(AuthResult::Success),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                return Ok(AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                })
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
        };
        let mut answers = Vec::with_capacity(prompts.len());
        for prompt in prompts {
            let asks_for_password =
                !prompt.echo && prompt.prompt.to_lowercase().contains("password");
            if let Some(known) = password.filter(|_| asks_for_password) {
                password = None;
                auth.tried_password = true;
                answers.push(known.to_string());
                continue;
            }
            let answer = match &config.challenge {
                Some(challenge) if challenge.prompt.is_interactive() => {
                    let request = SshChallengeRequest {
                        connection_id: challenge.connection_id,
                        connection_name: challenge.connection_name.clone(),
                        account: auth.hop.to_string(),
                        name: name.clone(),
                        instructions: instructions.clone(),
                        prompt: prompt.prompt.clone(),
                        echo: prompt.echo,
                    };
                    match challenge.prompt.answer_ssh_challenge(request).await? {
                        Some(answer) => answer,
                        None => {
                            return Err(SshAuthenticationError::ChallengeCancelled {
                                hop: auth.hop.to_string(),
                                prompt: prompt.prompt.trim().to_string(),
                            }
                            .into())
                        }
                    }
                }
                // Nobody can answer, so the empty answer ends the exchange
                // with the host's refusal and the methods it still accepts.
                _ => String::new(),
            };
            answers.push(answer);
        }
        response = match within(session.authenticate_keyboard_interactive_respond(answers)).await? {
            Ok(response) => response,
            Err(error) => return Err(auth.closed(error)),
        };
    }
}

/// SSH tunnel information
#[derive(Debug)]
pub struct TunnelInfo {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub created_at: Instant,
}

impl Clone for TunnelInfo {
    fn clone(&self) -> Self {
        Self {
            local_port: self.local_port,
            remote_host: self.remote_host.clone(),
            remote_port: self.remote_port,
            created_at: self.created_at,
        }
    }
}

/// SSH tunnel status
#[derive(Debug, Clone, PartialEq)]
pub enum TunnelStatus {
    Disconnected,
    Connecting,
    Connected,
    Failed(String),
}

/// SSH client handler with access to tunnel state
struct SshClientHandler {
    status: Arc<StdMutex<TunnelStatus>>,
    is_running: Arc<StdMutex<bool>>,
    host: String,
    port: u16,
}

impl russh_client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // A host certificate is checked as the key it certifies, since
        // known_hosts lines naming a certificate authority are not read.
        let server_public_key = match server_key {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            russh::keys::PublicKeyOrCertificate::Certificate(certificate) => {
                russh::keys::PublicKey::new(certificate.public_key().clone(), "")
            }
        };
        let server_public_key = &server_public_key;
        // The file OpenSSH keeps on every platform. russh's own default is
        // `~/ssh/known_hosts` on Windows, which nothing writes to.
        let trusted = match dirs::home_dir() {
            Some(home) => check_known_hosts_path(
                &self.host,
                self.port,
                server_public_key,
                home.join(".ssh").join("known_hosts"),
            )?,
            None => false,
        };
        if !trusted {
            tracing::error!(
                host = %self.host,
                port = self.port,
                fingerprint = %server_public_key.fingerprint(HashAlg::Sha256),
                "SSH server key is not present in known_hosts"
            );
        }
        Ok(trusted)
    }
}

impl Drop for SshClientHandler {
    fn drop(&mut self) {
        tracing::info!("SSH session ended, marking tunnel as disconnected");
        if let Ok(mut running) = self.is_running.lock() {
            *running = false;
        }
        if let Ok(mut status) = self.status.lock() {
            *status = TunnelStatus::Disconnected;
        }
    }
}

/// Connection identifier for tracking active connections
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ConnectionId(pub String);

/// Real SSH tunnel implementation using russh
pub struct SshTunnel {
    session: Option<SshHandle<SshClientHandler>>,
    /// Sessions to the jump hosts, kept open while the tunnel runs through
    /// them.
    jump_sessions: Vec<SshHandle<SshClientHandler>>,
    config: SshTunnelConfig,
    status: Arc<StdMutex<TunnelStatus>>,
    is_running: Arc<StdMutex<bool>>,
    active_connections: Arc<StdMutex<std::collections::HashSet<ConnectionId>>>,
    runtime_handle: tokio::runtime::Handle,
    tunnel_task: Option<tokio::task::JoinHandle<()>>,
}

impl SshTunnel {
    pub async fn create(
        config: SshTunnelConfig,
        runtime_handle: tokio::runtime::Handle,
    ) -> Result<Self> {
        tracing::info!(
            "Creating SSH tunnel to {}:{} -> {}:{}",
            config.ssh_host,
            config.ssh_port,
            config.remote_host,
            config.remote_port
        );

        let tunnel = Self {
            session: None,
            jump_sessions: Vec::new(),
            config,
            status: Arc::new(StdMutex::new(TunnelStatus::Disconnected)),
            is_running: Arc::new(StdMutex::new(false)),
            active_connections: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            runtime_handle,
            tunnel_task: None,
        };

        Ok(tunnel)
    }

    /// Get tunnel information
    pub fn get_info(&self) -> TunnelInfo {
        TunnelInfo {
            local_port: self.config.local_port,
            remote_host: self.config.remote_host.clone(),
            remote_port: self.config.remote_port,
            created_at: Instant::now(),
        }
    }

    /// Set the tunnel task to keep it alive
    pub fn set_tunnel_task(&mut self, task: tokio::task::JoinHandle<()>) {
        self.tunnel_task = Some(task);
    }

    /// Check if tunnel is healthy (non-async version)
    pub fn is_healthy_sync(&self) -> bool {
        self.status
            .lock()
            .ok()
            .map(|status| matches!(*status, TunnelStatus::Connected))
            .unwrap_or(false)
    }

    /// Check if tunnel is healthy
    pub async fn is_healthy(&self) -> bool {
        self.is_healthy_sync()
    }

    /// Establish the SSH connection and set up TCP forwarding
    pub async fn connect(&mut self) -> Result<()> {
        tracing::info!(
            "Connecting SSH tunnel to {}@{}:{}",
            self.config.ssh_user,
            self.config.ssh_host,
            self.config.ssh_port
        );

        // Clean up any existing tunnel before reconnecting
        if let Ok(mut running) = self.is_running.lock() {
            *running = false;
        }
        if let Some(task) = self.tunnel_task.take() {
            task.abort();
        }
        // Give a moment for the disconnect to complete
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        if let Ok(mut status) = self.status.lock() {
            *status = TunnelStatus::Connecting;
        }

        let hops = plan_hops(
            &self.config,
            &SshConfigFile::load_user(),
            &local_user_name(),
        )?;
        let ssh_config = Arc::new(SshConfig::default());
        let mut sessions: Vec<SshHandle<SshClientHandler>> = Vec::new();
        let last = hops.len() - 1;
        for (ix, hop) in hops.iter().enumerate() {
            // Known hosts are checked for every hop, against its real name.
            let handler = SshClientHandler {
                status: Arc::clone(&self.status),
                is_running: Arc::clone(&self.is_running),
                host: hop.host.clone(),
                port: hop.port,
            };
            let connected = match sessions.last() {
                None => {
                    russh_client::connect(
                        Arc::clone(&ssh_config),
                        (hop.host.as_str(), hop.port),
                        handler,
                    )
                    .await
                }
                Some(previous) => {
                    let channel = previous
                        .channel_open_direct_tcpip(
                            hop.host.clone(),
                            u32::from(hop.port),
                            "127.0.0.1",
                            0,
                        )
                        .await
                        .map_err(|error| {
                            anyhow::anyhow!(t!(
                                "database.jump_host_unreachable",
                                hop = hop,
                                error = error
                            ))
                        })?;
                    russh_client::connect_stream(
                        Arc::clone(&ssh_config),
                        channel.into_stream(),
                        handler,
                    )
                    .await
                }
            };
            let mut session = connected.map_err(|e| match e {
                russh::Error::UnknownKey => anyhow::anyhow!(t!(
                    "database.ssh_unknown_host_key",
                    host = hop.host,
                    port = hop.port
                )),
                e => anyhow::anyhow!(t!("database.ssh_connect_failed", hop = hop, error = e)),
            })?;
            authenticate(&mut session, hop, &self.config, ix == last).await?;
            sessions.push(session);
        }
        let session = sessions
            .pop()
            .ok_or_else(|| anyhow::anyhow!("No SSH host to connect to"))?;
        self.jump_sessions = sessions;

        self.session = Some(session);
        if let Ok(mut status) = self.status.lock() {
            *status = TunnelStatus::Connected;
        }

        // Set up TCP forwarding and store the task
        let task = self.setup_tcp_forwarding().await?;
        self.tunnel_task = Some(task);

        tracing::info!("SSH tunnel established successfully");
        Ok(())
    }

    /// Set up TCP forwarding to handle actual tunneling
    async fn setup_tcp_forwarding(&mut self) -> Result<tokio::task::JoinHandle<()>> {
        let remote_host = self.config.remote_host.clone();
        let remote_port = self.config.remote_port;
        let local_port = self.config.local_port;
        let is_running = Arc::clone(&self.is_running);
        let status = Arc::clone(&self.status);

        if let Ok(mut running) = is_running.lock() {
            *running = true;
        }

        // Create local listener
        let listener = TcpListener::bind(format!("127.0.0.1:{}", local_port))
            .await
            .map_err(|e| {
                if let Ok(mut status) = status.lock() {
                    *status = TunnelStatus::Failed(
                        t!("database.ssh_bind_failed", error = e).into_owned(),
                    );
                }
                anyhow::anyhow!(t!("database.ssh_bind_failed", error = e))
            })?;

        tracing::info!(
            "SSH tunnel listening on 127.0.0.1:{} (remote port: {})",
            local_port,
            remote_port
        );

        // Wrap the session in Arc<TokioMutex<>> so it can be shared between connection tasks
        let session = self
            .session
            .take()
            .ok_or_else(|| anyhow::anyhow!("SSH session must be established before forwarding"))?;
        let session = Arc::new(tokio::sync::Mutex::new(session));
        let active_connections = Arc::clone(&self.active_connections);

        tracing::debug!("Using tokio runtime handle for SSH tunnel spawn");
        let runtime_handle = self.runtime_handle.clone();
        let runtime_handle_inner = runtime_handle.clone();
        let task = runtime_handle.spawn(async move {
            // Handle incoming connections
            loop {
                let accept_result = listener.accept().await;

                // Check if tunnel is still running after accept
                if !is_running.lock().ok().map(|r| *r).unwrap_or(false) {
                    break;
                }

                match accept_result {
                    Ok((mut local_socket, _)) => {
                        let remote_host = remote_host.clone();
                        let remote_port = remote_port;
                        let local_port = local_port;
                        let session = Arc::clone(&session);
                        let active_connections = Arc::clone(&active_connections);
                        let is_running_check = Arc::clone(&is_running);
                        let runtime_handle = runtime_handle_inner.clone();

                        // Generate a unique connection ID
                        let connection_id = ConnectionId(format!(
                            "{}:{}->{}:{}-{}",
                            "127.0.0.1",
                            local_port,
                            remote_host,
                            remote_port,
                            uuid::Uuid::new_v4()
                        ));

                        // Add connection to tracking
                        if let Ok(mut connections) = active_connections.lock() {
                            connections.insert(connection_id.clone());
                        }

                        // Handle connection in background task
                        runtime_handle.spawn(async move {
                            tracing::debug!("Processing connection {}", connection_id.0);

                            // Check if tunnel is still running
                            if !is_running_check.lock().ok().map(|r| *r).unwrap_or(false) {
                                tracing::debug!("Tunnel no longer running, rejecting connection {}", connection_id.0);
                                return;
                            }

                            // Open SSH channel to remote host:port
                            let ssh_channel = {
                                let session = session.lock().await;
                                session.channel_open_direct_tcpip(
                                    &remote_host,
                                    remote_port as u32,
                                    "127.0.0.1",
                                    local_port as u32
                                ).await
                            };

                            match ssh_channel {
                                Ok(ssh_channel) => {
                                    let mut ssh_stream = ssh_channel.into_stream();

                                    // Copy data bidirectionally between local socket and SSH stream
                                    match copy_bidirectional(&mut local_socket, &mut ssh_stream).await {
                                        Ok((bytes_to_local, bytes_to_remote)) => {
                                            tracing::debug!("Connection {} completed. {} bytes to local, {} bytes to remote",
                                                connection_id.0, bytes_to_local, bytes_to_remote);
                                        }
                                        Err(e) => {
                                            tracing::error!("Error copying data for connection {}: {}", connection_id.0, e);
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!("Failed to open SSH forwarding channel for connection {}: {}", connection_id.0, e);
                                }
                            }

                            // Remove connection from tracking
                            if let Ok(mut connections) = active_connections.lock() {
                                connections.remove(&connection_id);
                            }
                        });
                    }
                    Err(e) => {
                        tracing::error!("Failed to accept SSH tunnel connection: {}", e);
                    }
                }
            }

            tracing::info!("SSH tunnel listener stopped");
        });

        Ok(task)
    }

    /// Disconnect the tunnel
    pub async fn disconnect(&mut self) -> Result<()> {
        tracing::info!("Disconnecting SSH tunnel");
        if let Ok(mut running) = self.is_running.lock() {
            *running = false;
        }
        if let Ok(mut status) = self.status.lock() {
            *status = TunnelStatus::Disconnected;
        }
        self.session = None;
        self.jump_sessions.clear();
        // Abort the task to stop the TCP forwarding
        if let Some(task) = self.tunnel_task.take() {
            task.abort();
        }
        Ok(())
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        tracing::debug!("Dropping SSH tunnel");
        if let Ok(mut running) = self.is_running.lock() {
            *running = false;
        }
        // Abort the task to stop the TCP forwarding
        if let Some(task) = self.tunnel_task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tunnel(host: &str, port: u16, user: &str, jumps: Option<&str>) -> SshTunnelConfig {
        SshTunnelConfig {
            ssh_host: host.to_string(),
            ssh_port: port,
            ssh_user: user.to_string(),
            ssh_password: None,
            ssh_private_key_path: None,
            ssh_private_key_password: None,
            jump_hosts: jumps.map(str::to_string),
            remote_host: "db".to_string(),
            remote_port: 5432,
            local_port: 0,
            challenge: None,
        }
    }

    fn hop(user: &str, host: &str, port: u16) -> String {
        format!("{user}@{host}:{port}")
    }

    #[test]
    fn hops_come_from_the_ssh_config() {
        let config = SshConfigFile::parse(
            "Host prod\n  HostName prod.internal\n  User deploy\n  Port 2222\n  ProxyJump gw1,admin@gw2:2200\n\
             Host gw1\n  HostName gw1.example.com\n  User jumper\n  IdentityFile /keys/gw\n",
            Path::new("/nowhere"),
        );
        let hops = plan_hops(&tunnel("prod", 22, "", None), &config, "me").unwrap();
        assert_eq!(
            hops.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                hop("jumper", "gw1.example.com", 22),
                hop("admin", "gw2", 2200),
                hop("deploy", "prod.internal", 2222),
            ]
        );
        assert_eq!(hops[0].identity_files, [PathBuf::from("/keys/gw")]);
    }

    #[test]
    fn the_dialog_wins_over_the_config() {
        let config = SshConfigFile::parse(
            "Host prod\n  User deploy\n  Port 2222\n  ProxyJump gw1\n",
            Path::new("/nowhere"),
        );
        // A user, a port other than 22 and jump hosts typed in the dialog
        // take precedence; `none` turns the config's ProxyJump off.
        let hops = plan_hops(
            &tunnel("prod", 2022, "alice", Some("bob@bastion")),
            &config,
            "me",
        )
        .unwrap();
        assert_eq!(
            hops.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [hop("bob", "bastion", 22), hop("alice", "prod", 2022)]
        );
        let hops = plan_hops(&tunnel("prod", 22, "", Some("none")), &config, "me").unwrap();
        assert_eq!(
            hops.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [hop("deploy", "prod", 2222)]
        );
        // Without any config the local user and port 22 are used.
        let hops = plan_hops(
            &tunnel("plain", 22, "", None),
            &SshConfigFile::default(),
            "me",
        )
        .unwrap();
        assert_eq!(hops[0].to_string(), hop("me", "plain", 22));
        assert!(plan_hops(&tunnel("x", 22, "", Some("a@:1")), &config, "me").is_err());
    }
}
