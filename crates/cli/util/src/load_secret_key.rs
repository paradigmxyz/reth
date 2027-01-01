use reth_fs_util::{self as fs, FsPathError};
use secp256k1::{Error as SecretKeyBaseError, SecretKey};
use std::{
    io,
    path::{Path, PathBuf},
};
use thiserror::Error;

/// Convenience function to create a new random [`SecretKey`]
pub fn rng_secret_key() -> SecretKey {
    SecretKey::new(&mut rand::rng())
}

/// Errors returned by loading a [`SecretKey`], including IO errors.
#[derive(Error, Debug)]
pub enum SecretKeyError {
    /// Error encountered during decoding of the secret key.
    #[error(transparent)]
    SecretKeyDecodeError(#[from] SecretKeyBaseError),

    /// Error related to file system path operations.
    #[error(transparent)]
    SecretKeyFsPathError(#[from] FsPathError),

    /// Represents an error when failed to access the key file.
    #[error("failed to access key file {secret_file:?}: {error}")]
    FailedToAccessKeyFile {
        /// The encountered IO error.
        error: io::Error,
        /// Path to the secret key file.
        secret_file: PathBuf,
    },

    /// Invalid hex string format.
    #[error("invalid hex string: {0}")]
    InvalidHexString(String),
}

/// Attempts to load a [`SecretKey`] from a specified path. If no file exists there, then it
/// generates a secret key and stores it in the provided path. I/O errors might occur during write
/// operations in the form of a [`SecretKeyError`]
pub fn get_secret_key(secret_key_path: &Path) -> Result<SecretKey, SecretKeyError> {
    let exists = secret_key_path.try_exists();

    match exists {
        Ok(true) => read_secret_key(secret_key_path),
        Ok(false) => {
            if let Some(dir) = secret_key_path.parent() {
                // Create parent directory
                fs::create_dir_all(dir)?;
            }

            let secret = rng_secret_key();
            let hex = alloy_primitives::hex::encode(secret.as_secret_bytes());
            fs::write(secret_key_path, hex)?;
            Ok(secret)
        }
        Err(error) => Err(SecretKeyError::FailedToAccessKeyFile {
            error,
            secret_file: secret_key_path.to_path_buf(),
        }),
    }
}

/// Parses a [`SecretKey`] from a hex string.
///
/// The hex string can optionally start with "0x".
pub fn parse_secret_key_from_hex(hex_str: &str) -> Result<SecretKey, SecretKeyError> {
    // Remove "0x" prefix if present
    let hex_str = hex_str.strip_prefix("0x").unwrap_or(hex_str);

    // Decode the hex string
    let bytes = alloy_primitives::hex::decode(hex_str)
        .map_err(|e| SecretKeyError::InvalidHexString(e.to_string()))?;

    // Parse into SecretKey
    SecretKey::from_secret_bytes(
        bytes.try_into().map_err(|_| SecretKeyBaseError::InvalidSecretKey)?,
    )
    .map_err(SecretKeyError::SecretKeyDecodeError)
}

/// Loads an existing [`SecretKey`] from a file.
pub fn read_secret_key(secret_key_path: &Path) -> Result<SecretKey, SecretKeyError> {
    Ok(fs::read_to_string(secret_key_path)?.trim_end().parse()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_secret_key_from_hex_without_prefix() {
        // Valid 32-byte hex string (64 characters)
        let hex = "4c0883a69102937d6231471b5dbb6204fe512961708279f8c5c58b3b9c4e8b8f";
        let result = parse_secret_key_from_hex(hex);
        assert!(result.is_ok());

        let secret_key = result.unwrap();
        assert_eq!(alloy_primitives::hex::encode(secret_key.to_secret_bytes()), hex);
    }

    #[test]
    fn test_parse_secret_key_from_hex_with_0x_prefix() {
        // Valid 32-byte hex string with 0x prefix
        let hex = "0x4c0883a69102937d6231471b5dbb6204fe512961708279f8c5c58b3b9c4e8b8f";
        let result = parse_secret_key_from_hex(hex);
        assert!(result.is_ok());

        let secret_key = result.unwrap();
        let expected = "4c0883a69102937d6231471b5dbb6204fe512961708279f8c5c58b3b9c4e8b8f";
        assert_eq!(alloy_primitives::hex::encode(secret_key.to_secret_bytes()), expected);
    }

    #[test]
    fn test_parse_secret_key_from_hex_invalid_length() {
        // Invalid length (not 32 bytes)
        let hex = "4c0883a69102937d";
        let result = parse_secret_key_from_hex(hex);
        assert!(matches!(
            result,
            Err(SecretKeyError::SecretKeyDecodeError(SecretKeyBaseError::InvalidSecretKey))
        ));
    }

    #[test]
    fn test_parse_secret_key_from_hex_invalid_chars() {
        // Invalid hex characters
        let hex = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
        let result = parse_secret_key_from_hex(hex);
        assert!(result.is_err());

        if let Err(SecretKeyError::InvalidHexString(_)) = result {
            // Expected error type
        } else {
            panic!("Expected InvalidHexString error");
        }
    }

    #[test]
    fn test_parse_secret_key_from_hex_empty() {
        let hex = "";
        let result = parse_secret_key_from_hex(hex);
        assert!(matches!(
            result,
            Err(SecretKeyError::SecretKeyDecodeError(SecretKeyBaseError::InvalidSecretKey))
        ));
    }

    #[test]
    fn test_get_secret_key_trailing_newline() {
        let hex = "4c0883a69102937d6231471b5dbb6204fe512961708279f8c5c58b3b9c4e8b8f";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");

        for contents in [hex.to_string(), format!("{hex}\n"), format!("{hex}\r\n")] {
            fs::write(&path, &contents).unwrap();
            assert_eq!(
                get_secret_key(&path).unwrap(),
                parse_secret_key_from_hex(hex).unwrap(),
                "{contents:?}"
            );
        }
    }

    #[test]
    fn test_get_secret_key_rejects_invalid_file() {
        let hex = "4c0883a69102937d6231471b5dbb6204fe512961708279f8c5c58b3b9c4e8b8f";
        let (start, end) = hex.split_at(32);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");

        // Empty, truncated, split over two lines, and two keys.
        for contents in [
            String::new(),
            format!("{start}\n"),
            format!("{start}\n{end}"),
            format!("{hex}\n{hex}"),
        ] {
            fs::write(&path, &contents).unwrap();
            assert!(
                matches!(
                    get_secret_key(&path),
                    Err(SecretKeyError::SecretKeyDecodeError(SecretKeyBaseError::InvalidSecretKey))
                ),
                "{contents:?}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        }
    }
}
