use crate::layers::BoxedLayer;
use clap::ValueEnum;
use std::{fmt, fmt::Display};
use tracing_appender::non_blocking::NonBlocking;
use tracing_subscriber::{layer::Filter, Layer, Registry};

/// Represents the logging format.
///
/// This enum defines the supported formats for logging output.
/// It is used to configure the format layer of a tracing subscriber.
#[derive(Debug, Copy, Clone, ValueEnum, Eq, PartialEq)]
pub enum LogFormat {
    /// Represents JSON formatting for logs.
    /// This format outputs log records as JSON objects,
    /// making it suitable for structured logging.
    Json,

    /// Represents logfmt (key=value) formatting for logs.
    /// This format is concise and human-readable,
    /// typically used in command-line applications.
    LogFmt,

    /// Represents terminal-friendly formatting for logs.
    Terminal,
}

impl LogFormat {
    /// Applies the specified logging format to create a new layer.
    ///
    /// # Arguments
    /// * `filter` - A filter layer (either `EnvFilter` or a `reload::Layer` wrapping one).
    /// * `color` - An optional string that enables or disables ANSI color codes in the logs.
    /// * `show_target` - The default target visibility for JSON and terminal output.
    /// * `file_writer` - An optional [`NonBlocking`] writer for directing logs to a file. When
    ///   `None`, logs are written to stdout.
    ///
    /// # Returns
    /// A `BoxedLayer<Registry>` that can be added to a tracing subscriber.
    ///
    /// # Environment
    /// * `RUST_LOG_TARGET` - Set to `0` to omit the target or any other value to include it. When
    ///   unset, logfmt includes the target by default.
    /// * `RUST_LOG_THREAD_IDS` - Set to any value other than `0` to include the emitting thread's
    ///   ID in log output. Thread IDs are omitted when it is unset. JSON and terminal output show
    ///   the Rust [`std::thread::ThreadId`], while logfmt output shows the OS thread ID.
    pub fn apply<F>(
        &self,
        filter: F,
        color: Option<String>,
        show_target: bool,
        file_writer: Option<NonBlocking>,
    ) -> BoxedLayer<Registry>
    where
        F: Filter<Registry> + Send + Sync + 'static,
    {
        let ansi = color.is_some_and(|color| {
            std::env::var("RUST_LOG_STYLE").map(|val| val != "never").unwrap_or(color != "never")
        });

        let target = std::env::var("RUST_LOG_TARGET")
            .map(|val| val != "0")
            .unwrap_or(show_target || matches!(self, Self::LogFmt));
        let thread_ids = std::env::var("RUST_LOG_THREAD_IDS").is_ok_and(|val| val != "0");

        match self {
            Self::Json => {
                let layer = tracing_subscriber::fmt::layer()
                    .json()
                    .with_ansi(ansi)
                    .with_target(target)
                    .with_thread_ids(thread_ids);
                if let Some(writer) = file_writer {
                    layer.with_writer(writer).with_filter(filter).boxed()
                } else {
                    layer.with_filter(filter).boxed()
                }
            }
            Self::LogFmt => {
                let layer = tracing_logfmt::builder()
                    .with_target(target)
                    .with_thread_ids(thread_ids)
                    .layer();
                if let Some(writer) = file_writer {
                    layer.with_writer(writer).with_filter(filter).boxed()
                } else {
                    layer.with_filter(filter).boxed()
                }
            }
            Self::Terminal => {
                let layer = tracing_subscriber::fmt::layer()
                    .with_ansi(ansi)
                    .with_target(target)
                    .with_thread_ids(thread_ids);
                if let Some(writer) = file_writer {
                    layer.with_writer(writer).with_filter(filter).boxed()
                } else {
                    layer.with_filter(filter).boxed()
                }
            }
        }
    }
}

impl Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json => write!(f, "json"),
            Self::LogFmt => write!(f, "logfmt"),
            Self::Terminal => write!(f, "terminal"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, process::Command};
    use tracing_subscriber::{filter::LevelFilter, prelude::*};

    #[test]
    fn logfmt_honors_target_override() {
        const CHILD: &str = "RETH_TEST_LOGFMT_TARGET_CHILD";
        if env::var_os(CHILD).is_some() {
            let layer = LogFormat::LogFmt.apply(LevelFilter::INFO, None, false, None);
            tracing::subscriber::with_default(Registry::default().with(layer), || {
                tracing::info!(target: "reth_test_logfmt", "logfmt target test");
            });
            return
        }

        let target_field = Some("target=reth_test_logfmt");
        for (setting, expected) in
            [(None, target_field), (Some("0"), None), (Some("enabled"), target_field)]
        {
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", "formatter::tests::logfmt_honors_target_override", "--nocapture"])
                .env(CHILD, "1");
            if let Some(setting) = setting {
                command.env("RUST_LOG_TARGET", setting);
            } else {
                command.env_remove("RUST_LOG_TARGET");
            }
            let output = command.output().unwrap();
            assert!(output.status.success());
            let stdout = String::from_utf8(output.stdout).unwrap();
            let event = stdout.lines().find(|line| line.contains("logfmt target test")).unwrap();
            assert_eq!(
                event.split_whitespace().find(|field| field.starts_with("target=")),
                expected
            );
        }
    }
}
