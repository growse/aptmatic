//! Resolve how to reach a host the way `ssh` would.
//!
//! Rather than reimplement `ssh_config` parsing, this asks OpenSSH itself with
//! `ssh -G`, which handles `Include`, `Match`, wildcards and `%h` expansion.

use anyhow::{Context, Result, bail};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{HostConfig, whoami};

/// Where to connect, and which files to use when doing so.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub hostname: String,
    pub user: String,
    pub port: u16,
    /// Name to look up in known_hosts in place of the hostname and port.
    pub host_key_alias: Option<String>,
    pub identity_files: Vec<PathBuf>,
    pub known_hosts_files: Vec<PathBuf>,
}

impl Target {
    /// What `ssh` does with no configuration at all.
    fn defaults(cfg: &HostConfig, home: &Path) -> Self {
        let ssh_dir = home.join(".ssh");
        Self {
            hostname: cfg.hostname.clone(),
            user: cfg.user.clone().unwrap_or_else(whoami),
            port: cfg.port.unwrap_or(22),
            host_key_alias: None,
            identity_files: ["id_ed25519", "id_rsa", "id_ecdsa"]
                .map(|name| ssh_dir.join(name))
                .into(),
            known_hosts_files: vec![
                ssh_dir.join("known_hosts"),
                ssh_dir.join("known_hosts2"),
                "/etc/ssh/ssh_known_hosts".into(),
                "/etc/ssh/ssh_known_hosts2".into(),
            ],
        }
    }

    /// Host and port to look the server up under in known_hosts.
    pub fn known_hosts_name(&self) -> (&str, u16) {
        match &self.host_key_alias {
            // OpenSSH uses an alias as is, whatever the port.
            Some(alias) => (alias, 22),
            None => (&self.hostname, self.port),
        }
    }
}

/// Settings from aptmatic's own config win over `ssh_config`. Without an `ssh`
/// binary to ask, fall back to OpenSSH's defaults.
pub fn resolve(cfg: &HostConfig) -> Result<Target> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/root"));

    let mut command = Command::new("ssh");
    command.arg("-G");
    // Passed as flags so that they override the file and `Match user` sees them.
    if let Some(user) = &cfg.user {
        command.args(["-l", user]);
    }
    if let Some(port) = cfg.port {
        command.args(["-p", &port.to_string()]);
    }
    // `--` so that a hostname can never be taken for an option.
    command.args(["--", &cfg.hostname]).stdin(Stdio::null());

    let output = match command.output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Target::defaults(cfg, &home)),
        Err(e) => return Err(e).context("run ssh -G"),
    };
    if !output.status.success() {
        bail!(
            "ssh -G {} failed: {}",
            cfg.hostname,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    parse(
        &String::from_utf8_lossy(&output.stdout),
        Target::defaults(cfg, &home),
        &home,
    )
}

/// Apply `ssh -G` output, one `keyword value` per line, on top of `target`.
fn parse(output: &str, mut target: Target, home: &Path) -> Result<Target> {
    let alias = target.hostname.clone();
    let mut identity_files = Vec::new();
    let mut user_known_hosts = None;
    let mut global_known_hosts = None;

    for line in output.lines() {
        let Some((keyword, value)) = line.split_once(' ') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match keyword.to_ascii_lowercase().as_str() {
            "hostname" => target.hostname = value.to_string(),
            "user" => target.user = value.to_string(),
            "port" => {
                target.port = value
                    .parse()
                    .with_context(|| format!("invalid port {value:?} from ssh -G"))?;
            }
            "hostkeyalias" => target.host_key_alias = Some(value.to_string()),
            "identityfile" => identity_files.push(value.to_string()),
            "userknownhostsfile" => user_known_hosts = Some(paths(value, home)),
            "globalknownhostsfile" => global_known_hosts = Some(paths(value, home)),
            // Connecting directly instead could reach a different machine.
            "proxyjump" | "proxycommand" if value != "none" => bail!(
                "ssh config reaches {alias} through a proxy ({keyword} {value}), \
                 which aptmatic doesn't support"
            ),
            _ => {}
        }
    }

    // Unlike other values, ssh -G leaves these unexpanded.
    if !identity_files.is_empty() {
        target.identity_files = identity_files
            .iter()
            .filter(|f| *f != "none")
            .map(|f| expand_tilde(&expand_tokens(f, &target, &alias, home), home))
            .collect();
    }
    if let (Some(user), Some(global)) = (user_known_hosts, global_known_hosts) {
        target.known_hosts_files = [user, global].concat();
    }
    Ok(target)
}

/// Split a list of files. ssh prints them space-separated without quoting, so
/// check first whether it's a single path that happens to contain spaces.
fn paths(value: &str, home: &Path) -> Vec<PathBuf> {
    let whole = expand_tilde(value, home);
    if whole.is_file() {
        return vec![whole];
    }
    value
        .split_whitespace()
        .filter(|p| *p != "none")
        .map(|p| expand_tilde(p, home))
        .collect()
}

fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(path),
    }
}

/// Expand the common `%` tokens. Any others are left alone, so the path won't
/// exist and is skipped.
fn expand_tokens(value: &str, target: &Target, alias: &str, home: &Path) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('d') => out.push_str(&home.to_string_lossy()),
            Some('h') => out.push_str(&target.hostname),
            Some('n') => out.push_str(alias),
            Some('p') => out.push_str(&target.port.to_string()),
            Some('r') => out.push_str(&target.user),
            Some('u') => out.push_str(&whoami()),
            Some(other) => out.extend(['%', other]),
            None => out.push('%'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Target {
        let cfg = HostConfig {
            hostname: "web".into(),
            user: Some("alice".into()),
            port: None,
            use_sudo: true,
            identity_file: None,
            group: None,
        };
        Target::defaults(&cfg, Path::new("/home/alice"))
    }

    fn parsed(output: &str) -> Target {
        parse(output, defaults(), Path::new("/home/alice")).unwrap()
    }

    #[test]
    fn empty_output_keeps_defaults() {
        assert_eq!(parsed(""), defaults());
        assert_eq!(defaults().port, 22);
    }

    #[test]
    fn applies_connection_settings() {
        let t = parsed("host web\nuser admin\nhostname web1.example.com\nport 2222\n");
        assert_eq!(t.hostname, "web1.example.com");
        assert_eq!(t.user, "admin");
        assert_eq!(t.known_hosts_name(), ("web1.example.com", 2222));
    }

    #[test]
    fn host_key_alias_replaces_name_and_port() {
        let t = parsed("hostname 10.0.0.1\nport 2222\nhostkeyalias web-key\n");
        assert_eq!(t.known_hosts_name(), ("web-key", 22));
    }

    #[test]
    fn identity_files_are_expanded_in_order() {
        // Tokens may refer to settings printed later.
        let t = parsed(
            "identityfile ~/.ssh/my key\nidentityfile %d/%n-%h-%r-%p-100%%-%C\n\
             identityfile none\nhostname h1\nuser bob\nport 23\n",
        );
        assert_eq!(
            t.identity_files,
            [
                PathBuf::from("/home/alice/.ssh/my key"),
                PathBuf::from("/home/alice/web-h1-bob-23-100%-%C"),
            ]
        );
    }

    #[test]
    fn identity_file_none_means_no_key_files() {
        assert!(parsed("identityfile none\n").identity_files.is_empty());
    }

    #[test]
    fn known_hosts_files_are_split_and_none_dropped() {
        let t = parsed("userknownhostsfile ~/a /b\nglobalknownhostsfile /c\n");
        assert_eq!(
            t.known_hosts_files,
            ["/home/alice/a", "/b", "/c"].map(PathBuf::from)
        );
        let t = parsed("userknownhostsfile none\nglobalknownhostsfile /c\n");
        assert_eq!(t.known_hosts_files, [PathBuf::from("/c")]);
    }

    #[test]
    fn proxies_are_refused() {
        for line in ["proxyjump bastion", "proxycommand nc %h %p"] {
            let err = parse(line, defaults(), Path::new("/")).unwrap_err();
            assert!(err.to_string().contains(line), "{err}");
        }
        assert_eq!(parsed("proxyjump none\nproxycommand none\n"), defaults());
    }

    #[test]
    fn bad_port_is_an_error() {
        assert!(parse("port banana", defaults(), Path::new("/")).is_err());
    }
}
