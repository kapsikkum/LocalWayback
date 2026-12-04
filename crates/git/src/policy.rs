//! Which upstream locations `git` may be pointed at.
//!
//! Mirror URLs reach a real `git` process. A hostile or careless URL can name
//! a local path, `file://`, a transport helper (`ext::sh -c ...`) or an option.
//! The policy is checked when a repository is registered, again before every
//! sync (rows may predate the policy), and passed to git as
//! `GIT_ALLOW_PROTOCOL` so git itself refuses anything else, including on
//! redirects and submodules.

use localwayback_core::config::GitConfig;

use crate::error::{GitError, Result};

/// Protocol names a config may list. `file` is governed by `allow_local`.
pub const KNOWN_PROTOCOLS: &[&str] = &["https", "http", "ssh", "git"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPolicy {
    protocols: Vec<String>,
    allow_local: bool,
}

impl Default for GitPolicy {
    fn default() -> Self {
        Self {
            protocols: KNOWN_PROTOCOLS.iter().map(|p| (*p).to_string()).collect(),
            allow_local: false,
        }
    }
}

/// How a URL reaches git.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport<'a> {
    Scheme(&'a str),
    /// `user@host:path` or `host:path`.
    Scp,
    /// A filesystem path.
    Local,
    /// `ext::...`, `fd::...` and other `<helper>::<address>` forms.
    Helper,
}

impl GitPolicy {
    pub fn new(protocols: &[String], allow_local: bool) -> Self {
        Self {
            protocols: protocols
                .iter()
                .map(|protocol| protocol.trim().to_ascii_lowercase())
                .filter(|protocol| !protocol.is_empty())
                .collect(),
            allow_local,
        }
    }

    pub fn from_config(config: &GitConfig) -> Self {
        Self::new(&config.allowed_protocols, config.allow_local)
    }

    pub fn allow_local(&self) -> bool {
        self.allow_local
    }

    pub fn protocols(&self) -> &[String] {
        &self.protocols
    }

    /// Value for `GIT_ALLOW_PROTOCOL` (colon separated).
    pub fn allow_protocol_env(&self) -> String {
        let mut list: Vec<&str> = self.protocols.iter().map(String::as_str).collect();
        if self.allow_local {
            list.push("file");
        }
        list.join(":")
    }

    /// Accept or refuse an upstream URL.
    pub fn check_url(&self, url: &str) -> Result<()> {
        let trimmed = url.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.chars().any(|ch| ch.is_control() || ch == ' ')
        {
            return Err(GitError::InvalidReference(url.to_string()));
        }
        match transport(trimmed) {
            Transport::Helper => Err(GitError::ProtocolNotAllowed(format!(
                "transport helpers such as ext:: are never allowed: {url}"
            ))),
            Transport::Local => {
                if self.allow_local {
                    Ok(())
                } else {
                    Err(GitError::ProtocolNotAllowed(format!(
                        "local paths need git.allow_local = true: {url}"
                    )))
                }
            }
            Transport::Scp => self.check_protocol("ssh", url),
            Transport::Scheme("file") => {
                if self.allow_local {
                    Ok(())
                } else {
                    Err(GitError::ProtocolNotAllowed(format!(
                        "file:// URLs need git.allow_local = true: {url}"
                    )))
                }
            }
            Transport::Scheme(scheme) => self.check_protocol(scheme, url),
        }
    }

    fn check_protocol(&self, protocol: &str, url: &str) -> Result<()> {
        if self
            .protocols
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(protocol))
        {
            Ok(())
        } else {
            Err(GitError::ProtocolNotAllowed(format!(
                "protocol {protocol:?} is not in git.allowed_protocols: {url}"
            )))
        }
    }
}

fn transport(url: &str) -> Transport<'_> {
    if let Some((scheme, _)) = url.split_once("://") {
        return Transport::Scheme(scheme);
    }
    if let Some((head, _)) = url.split_once("::")
        && !head.is_empty()
        && head
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return Transport::Helper;
    }
    if url.starts_with('/') || url.starts_with('.') || url.starts_with('~') {
        return Transport::Local;
    }
    // scp-like: a colon that appears before any slash.
    if let Some(colon) = url.find(':')
        && !url[..colon].contains('/')
    {
        return Transport::Scp;
    }
    Transport::Local
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permissive_local() -> GitPolicy {
        GitPolicy::new(&["https".to_string()], true)
    }

    #[test]
    fn defaults_allow_remote_and_refuse_local() {
        let policy = GitPolicy::default();
        for ok in [
            "https://github.com/acme/widgets.git",
            "http://example.org/a/b",
            "ssh://git@example.org/a/b.git",
            "git://example.org/a/b.git",
            "git@github.com:acme/widgets.git",
        ] {
            assert!(policy.check_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "/srv/git/acme/widgets",
            "./relative/repo",
            "relative/repo",
            "file:///srv/git/acme/widgets",
            "ext::sh -c touch /tmp/pwned",
            "ext::sh%20-c",
            "fd::3",
            "--upload-pack=touch /tmp/x",
            "-oProxyCommand=x",
            "ftp://example.org/a/b",
            "",
            "https://example.org/a b",
        ] {
            assert!(policy.check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn allow_local_opens_paths_and_file_urls_only() {
        let policy = permissive_local();
        assert!(policy.check_url("/tmp/fixture").is_ok());
        assert!(policy.check_url("file:///tmp/fixture").is_ok());
        assert!(policy.check_url("ext::sh -c x").is_err());
        assert!(policy.check_url("ssh://example.org/a/b").is_err());
        assert!(policy.check_url("git@github.com:a/b.git").is_err());
    }

    #[test]
    fn protocol_list_is_enforced_and_exported() {
        let https_only = GitPolicy::new(&["https".to_string()], false);
        assert!(https_only.check_url("https://example.org/a/b").is_ok());
        assert!(https_only.check_url("http://example.org/a/b").is_err());
        assert_eq!(https_only.allow_protocol_env(), "https");
        assert_eq!(permissive_local().allow_protocol_env(), "https:file");
        assert_eq!(
            GitPolicy::default().allow_protocol_env(),
            "https:http:ssh:git"
        );
    }
}
