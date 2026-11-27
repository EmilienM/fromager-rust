//! Minimal `.netrc` credential lookup for authenticated index requests.
//!
//! The file is the one `uv` and `pip` already honor. Only the keywords needed
//! to authenticate to a simple index are interpreted: `machine`, `login`,
//! `password`, and `default`. Everything else, including `account`, is ignored,
//! and a file that cannot be read yields no credentials, so a missing netrc
//! changes nothing. A `default` entry applies to every host, per standard netrc
//! semantics, including the third-party blob hosts a cache page links to.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// One `machine` entry, or the `default` entry when `default` is set.
#[derive(Clone, PartialEq, Eq)]
struct Entry {
    machine: Option<String>,
    default: bool,
    login: String,
    password: String,
}

/// Print an entry without its password.
///
/// The derived `Debug` would print credentials in a panic payload or a log
/// line, so `password` is always redacted.
impl std::fmt::Debug for Entry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Entry")
            .field("machine", &self.machine)
            .field("default", &self.default)
            .field("login", &self.login)
            .field("password", &"***")
            .finish()
    }
}

/// Credentials read from a `.netrc` file.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Netrc {
    entries: Vec<Entry>,
}

/// Print the loaded entries; each entry redacts its own password.
impl std::fmt::Debug for Netrc {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Netrc")
            .field("entries", &self.entries)
            .finish()
    }
}

impl Netrc {
    /// Load credentials from the file named by `NETRC`, or `~/.netrc`.
    ///
    /// An unset variable and an unreadable file both mean no credentials.
    pub fn load() -> Self {
        match netrc_path(
            std::env::var_os("NETRC").as_deref(),
            std::env::var_os("HOME").as_deref(),
        ) {
            Some(path) => Self::load_file(&path),
            None => Self::default(),
        }
    }

    /// Load credentials from `path`, treating an unreadable file as none.
    pub fn load_file(path: &Path) -> Self {
        fs::read_to_string(path).map_or_else(|_| Self::default(), |text| Self::parse(&text))
    }

    /// Parse netrc text.
    ///
    /// A keyword at the end of the file yields an empty value rather than
    /// failing, a `machine` without a host is dropped, and unknown keywords are
    /// ignored rather than failing the whole file.
    pub fn parse(text: &str) -> Self {
        let mut entries = Vec::new();
        let mut current: Option<Entry> = None;
        let mut tokens = text.split_whitespace();
        while let Some(token) = tokens.next() {
            match token {
                "machine" => {
                    entries.extend(current.take().filter(|entry| entry.machine.is_some()));
                    current = Some(Entry {
                        machine: tokens.next().map(ToOwned::to_owned),
                        default: false,
                        login: String::new(),
                        password: String::new(),
                    });
                }
                "default" => {
                    entries.extend(current.take().filter(|entry| entry.machine.is_some()));
                    current = Some(Entry {
                        machine: None,
                        default: true,
                        login: String::new(),
                        password: String::new(),
                    });
                }
                "login" => {
                    if let Some(entry) = current.as_mut() {
                        entry.login = tokens.next().unwrap_or_default().to_owned();
                    }
                }
                "password" => {
                    if let Some(entry) = current.as_mut() {
                        entry.password = tokens.next().unwrap_or_default().to_owned();
                    }
                }
                // `account` takes a value but is not used for HTTP auth.
                "account" => {
                    tokens.next();
                }
                _ => {}
            }
        }
        entries.extend(current.filter(|entry| entry.default || entry.machine.is_some()));
        Self { entries }
    }

    /// The `(login, password)` pair for `host`.
    ///
    /// A matching `machine` entry wins; otherwise the `default` entry applies.
    /// An entry without a login is ignored, because an empty username cannot
    /// authenticate anything.
    pub fn credentials(&self, host: &str) -> Option<(&str, &str)> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.machine.as_deref() == Some(host))
            .or_else(|| self.entries.iter().find(|entry| entry.default))?;
        (!entry.login.is_empty()).then_some((entry.login.as_str(), entry.password.as_str()))
    }
}

/// Resolve the netrc path: `NETRC` wins, then `~/.netrc`.
fn netrc_path(netrc: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(path) = netrc {
        return Some(PathBuf::from(path));
    }
    home.map(|home| Path::new(home).join(".netrc"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_debug_redacts_passwords() {
        // Arrange: one entry whose password must never reach a log line or a
        // panic payload.
        let netrc = Netrc::parse("machine index.test login alice password s3cret\n");

        // Act
        let debug = format!("{netrc:?}");

        // Assert: the password is absent and a redaction marker stands in.
        // The messages stay static so a regression never prints the secret.
        assert!(!debug.contains("s3cret"), "password leaked in Debug output");
        assert!(
            debug.contains("***"),
            "redaction marker missing in Debug output"
        );
    }

    #[test]
    fn test_parse_machine_entries() {
        // Arrange: two entries, one carrying an ignored account field.
        let text = "machine index.test login alice password s3cret account unused\n\
                    machine cache.test login bob password hunter2\n";

        // Act
        let netrc = Netrc::parse(text);

        // Assert: each host resolves to its own credentials.
        assert_eq!(netrc.credentials("index.test"), Some(("alice", "s3cret")));
        assert_eq!(netrc.credentials("cache.test"), Some(("bob", "hunter2")));
        assert_eq!(netrc.credentials("other.test"), None);
    }

    #[test]
    fn test_parse_falls_back_to_the_default_entry() {
        // Arrange
        let text = "machine index.test login alice password s3cret\n\
                    default login anonymous password anonymous\n";

        // Act
        let netrc = Netrc::parse(text);

        // Assert: an unknown host uses the default credentials.
        assert_eq!(
            netrc.credentials("cache.test"),
            Some(("anonymous", "anonymous"))
        );
    }

    #[test]
    fn test_parse_ignores_incomplete_and_unknown_content() {
        // Arrange: a password keyword with no value, and a machine keyword with
        // no host.
        let truncated = Netrc::parse("machine index.test login alice password");
        let nameless = Netrc::parse("machine");

        // Act / Assert: the truncated entry keeps its login but no password,
        // and the nameless machine is neither an entry nor a default.
        assert_eq!(truncated.credentials("index.test"), Some(("alice", "")));
        assert_eq!(nameless.credentials("cache.test"), None);
    }

    #[test]
    fn test_load_file_treats_a_missing_file_as_no_credentials() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();

        // Act
        let netrc = Netrc::load_file(&dir.path().join("absent"));

        // Assert
        assert_eq!(netrc, Netrc::default());
    }

    #[test]
    fn test_netrc_path_prefers_the_environment() {
        // Arrange / Act / Assert: NETRC wins over HOME, HOME supplies the
        // fallback, and neither yields no path.
        assert_eq!(
            netrc_path(
                Some(OsStr::new("/custom/netrc")),
                Some(OsStr::new("/home/u"))
            ),
            Some(PathBuf::from("/custom/netrc"))
        );
        assert_eq!(
            netrc_path(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.netrc"))
        );
        assert_eq!(netrc_path(None, None), None);
    }
}
