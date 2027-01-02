use crate::error::EthStatsError;
use std::str::FromStr;

/// Credentials for connecting to an `EthStats` server
///
/// Contains the node identifier, authentication secret, and server host
/// information needed to establish a connection with the `EthStats` service.
#[derive(Debug, Clone)]
pub(crate) struct EthstatsCredentials {
    /// Unique identifier for this node in the `EthStats` network
    pub node_id: String,
    /// Authentication secret for the `EthStats` server
    pub secret: String,
    /// Host address of the `EthStats` server
    pub host: String,
    /// Whether to use secure `WebSocket` (`WSS`) connection
    pub use_tls: bool,
}

impl FromStr for EthstatsCredentials {
    type Err = EthStatsError;

    /// Parse credentials from a string in the format "`node_id:secret@host`" or
    /// "`node_id:secret@wss://host`"
    ///
    /// Supports the following formats:
    /// - `node_id:secret@host` - Uses plain `WebSocket` (`ws://`)
    /// - `node_id:secret@ws://host` - Explicitly use plain `WebSocket`
    /// - `node_id:secret@wss://host` - Use secure `WebSocket` (`WSS`)
    ///
    /// # Arguments
    /// * `s` - String containing credentials
    ///
    /// # Returns
    /// * `Ok(EthstatsCredentials)` - Successfully parsed credentials
    /// * `Err(EthStatsError::InvalidUrl)` - Invalid format or missing separators
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Split on the last `@` and `:` like geth, so a secret may contain `@` and a node id both.
        let (creds, host) = s
            .rsplit_once('@')
            .ok_or_else(|| EthStatsError::InvalidUrl("Missing '@' separator".to_string()))?;
        let mut host = host.to_string();
        let (node_id, secret) = creds.rsplit_once(':').ok_or_else(|| {
            EthStatsError::InvalidUrl("Missing ':' separator in credentials".to_string())
        })?;

        // Detect and strip protocol prefix if present
        let mut use_tls = false;
        if let Some(stripped) = host.strip_prefix("wss://") {
            use_tls = true;
            host = stripped.to_string();
        } else if let Some(stripped) = host.strip_prefix("ws://") {
            use_tls = false;
            host = stripped.to_string();
        }

        Ok(Self { node_id: node_id.to_string(), secret: secret.to_string(), host, use_tls })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_credentials_with_separators_in_parts() {
        let creds = EthstatsCredentials::from_str("my:node:p@ss@wss://stats.example.org").unwrap();
        assert_eq!(creds.node_id, "my:node");
        assert_eq!(creds.secret, "p@ss");
        assert_eq!(creds.host, "stats.example.org");
        assert!(creds.use_tls);
    }
}
