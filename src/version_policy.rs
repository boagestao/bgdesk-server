//! Minimum BGDesk app version accepted by this rendezvous server.
//!
//! Remote access is made by BGDesk staff: a controller below `min-version` is refused with a
//! message that every BGDesk version shows (`PunchHoleResponse.other_failure`). A customer
//! computer below it is, by default, still reachable: the staff app is told to warn that the
//! customer must update (`bgdesk_peer_outdated`). `outdated-peer-policy=block` refuses it instead.
//! Without `min-version`, nothing is checked.
//!
//! The comparison follows the BGDesk revision scheme, not RustDesk's version number:
//! `1.5.1 < 1.5.1-1 < 1.5.1-10 < 1.5.3 < 1.5.3-1`. A missing or unparsable version counts as
//! outdated, since every BGDesk version reports a valid one.

use crate::common::get_arg;
use hbb_common::log;

pub const CONTROLLER_OUTDATED: &str = "Seu BGDesk está desatualizado. Atualize em https://bgdesk.com para continuar acessando os clientes.";
pub const PEER_OUTDATED: &str = "O BGDesk do cliente está desatualizado. Peça para ele atualizar em https://bgdesk.com.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutdatedPeer {
    /// Connect, and tell the staff app the customer must update.
    Warn,
    /// Refuse the connection with [`PEER_OUTDATED`].
    Block,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionPolicy {
    min: Option<[u16; 4]>,
    block_outdated_peers: bool,
}

impl VersionPolicy {
    pub fn new(min_version: &str, outdated_peer_policy: &str) -> Result<Self, String> {
        let min_version = min_version.trim();
        let min = if min_version.is_empty() {
            None
        } else {
            Some(parse(min_version).ok_or_else(|| format!("invalid min-version: {min_version}"))?)
        };
        let block_outdated_peers = match outdated_peer_policy.trim() {
            "" | "warn" => false,
            "block" => true,
            other => return Err(format!("invalid outdated-peer-policy: {other} (warn or block)")),
        };
        Ok(Self {
            min,
            block_outdated_peers,
        })
    }

    pub fn from_args() -> Self {
        match Self::new(&get_arg("min-version"), &get_arg("outdated-peer-policy")) {
            Ok(policy) => {
                log::info!("version policy: {:?}", policy);
                policy
            }
            Err(err) => {
                // A typo must not lock every technician out: keep serving without the check.
                log::error!("{err}; version check disabled");
                Self::default()
            }
        }
    }

    fn is_outdated(&self, version: &str) -> bool {
        match self.min {
            None => false,
            Some(min) => parse(version.trim()).map_or(true, |version| version < min),
        }
    }

    /// The computer that starts the connection (BGDesk staff).
    pub fn controller_outdated(&self, version: &str) -> bool {
        self.is_outdated(version)
    }

    /// The customer computer that answers the connection.
    pub fn outdated_peer(&self, version: &str) -> Option<OutdatedPeer> {
        self.is_outdated(version).then_some(if self.block_outdated_peers {
            OutdatedPeer::Block
        } else {
            OutdatedPeer::Warn
        })
    }
}

/// Same rules as the app's `update_source::parse_update_version`.
fn parse(version: &str) -> Option<[u16; 4]> {
    let (base, revision) = version.split_once('-').unwrap_or((version, "0"));
    let parts: Vec<_> = base.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut result = [0; 4];
    for (index, value) in parts.into_iter().chain(std::iter::once(revision)).enumerate() {
        if value.is_empty()
            || !value.bytes().all(|b| b.is_ascii_digit())
            || (value.len() > 1 && value.starts_with('0'))
        {
            return None;
        }
        result[index] = value.parse().ok()?;
    }
    if result[..3] == [0, 0, 0] || (version.contains('-') && result[3] == 0) {
        return None;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_bgdesk_revisions() {
        let versions = ["1.4.8", "1.5.1", "1.5.1-1", "1.5.1-3", "1.5.1-10", "1.5.3", "1.5.3-1", "1.5.3-2", "1.6.0"];
        for pair in versions.windows(2) {
            assert!(parse(pair[0]).unwrap() < parse(pair[1]).unwrap(), "{pair:?}");
        }
        for invalid in ["", "1.5", "1.5.3.1", "1.5.3-0", "1.5.3-a", "01.5.3", "0.0.0", "1.5.3-1+72"] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn without_a_minimum_nothing_is_checked() {
        let policy = VersionPolicy::new("", "").unwrap();
        assert!(!policy.controller_outdated(""));
        assert_eq!(policy.outdated_peer("1.4.8"), None);
    }

    #[test]
    fn checks_controllers_and_warns_about_customers_by_default() {
        let policy = VersionPolicy::new("1.5.3-1", "").unwrap();
        for old in ["1.5.3", "1.5.1-3", "1.4.8", "", "garbage"] {
            assert!(policy.controller_outdated(old), "{old}");
            assert_eq!(policy.outdated_peer(old), Some(OutdatedPeer::Warn), "{old}");
        }
        for current in ["1.5.3-1", "1.5.3-2", "1.6.0"] {
            assert!(!policy.controller_outdated(current), "{current}");
            assert_eq!(policy.outdated_peer(current), None, "{current}");
        }
    }

    #[test]
    fn can_block_outdated_customers() {
        let policy = VersionPolicy::new("1.5.3-1", "block").unwrap();
        assert_eq!(policy.outdated_peer("1.5.1-3"), Some(OutdatedPeer::Block));
        assert_eq!(policy.outdated_peer("1.5.3-1"), None);
    }

    #[test]
    fn rejects_invalid_settings() {
        assert!(VersionPolicy::new("1.5", "").is_err());
        assert!(VersionPolicy::new("1.5.3-1", "maybe").is_err());
    }
}
