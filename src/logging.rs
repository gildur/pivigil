use tracing::{Span, Subscriber};
use tracing_subscriber::{EnvFilter, filter::ParseError, fmt::MakeWriter};

fn filter(value: Option<&str>) -> Result<EnvFilter, ParseError> {
    EnvFilter::try_new(
        value
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("info"),
    )
}

fn subscriber<W>(filter: EnvFilter, writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .finish()
}

pub fn init() {
    let value = std::env::var("RUST_LOG");
    let (filter, warning) = match value {
        Ok(value) => match filter(Some(&value)) {
            Ok(filter) => (filter, None),
            Err(error) => (EnvFilter::new("info"), Some(error.to_string())),
        },
        Err(std::env::VarError::NotPresent) => (filter(None).unwrap(), None),
        Err(error) => (EnvFilter::new("info"), Some(error.to_string())),
    };
    tracing::subscriber::set_global_default(subscriber(filter, std::io::stderr))
        .expect("install tracing subscriber");
    if let Some(error) = warning {
        tracing::warn!(%error, "invalid RUST_LOG; using INFO filter");
    }
}

/// Carry the subscriber and parented span into a new OS thread, including cleanup.
pub fn in_thread<T>(span: Span, task: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    move || tracing::dispatcher::with_default(&dispatch, || span.in_scope(task))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn capture(value: Option<&str>, task: impl FnOnce()) -> String {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        tracing::subscriber::with_default(
            subscriber(filter(value).unwrap(), move || writer.clone()),
            task,
        );
        String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn default_and_empty_filters_select_info_and_higher() {
        for value in [None, Some(""), Some("  ")] {
            let output = capture(value, || {
                tracing::debug!("hidden debug");
                tracing::info!("visible info");
                tracing::warn!("visible warning");
                tracing::error!("visible error");
            });
            assert!(!output.contains("hidden debug"), "{output}");
            for message in ["visible info", "visible warning", "visible error"] {
                assert!(output.contains(message), "{output}");
            }
            assert!(!output.contains('\u{1b}'), "{output}");
        }
    }

    #[test]
    fn custom_filter_selects_module_and_severity() {
        let output = capture(Some("warn,pivigil::logging=debug"), || {
            tracing::debug!("module debug");
            tracing::info!(target: "other", "hidden info");
            tracing::warn!(target: "other", "other warning");
        });
        assert!(output.contains("module debug"), "{output}");
        assert!(output.contains("other warning"), "{output}");
        assert!(!output.contains("hidden info"), "{output}");
        assert!(filter(Some("pivigil=invalid-level")).is_err());
    }

    #[test]
    fn errors_keep_the_full_chain() {
        let output = capture(None, || {
            let error = anyhow::anyhow!("root cause").context("outer context");
            tracing::error!(error = %format_args!("{error:#}"), "application failed");
        });
        assert!(output.contains("outer context: root cause"), "{output}");
        assert!(output.contains("ERROR"), "{output}");
    }

    #[test]
    fn thread_context_includes_parent_fields_and_cleanup() {
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                tracing::info!("worker cleaned up");
            }
        }
        let output = capture(None, || {
            let _parent = tracing::info_span!("camera_capture", camera_index = 7).entered();
            let worker = tracing::info_span!("recording_worker");
            std::thread::spawn(in_thread(worker, || {
                let _cleanup = Cleanup;
                tracing::info!("worker running");
            }))
            .join()
            .unwrap();
        });
        for line in output.lines() {
            assert!(line.contains("camera_capture{camera_index=7}"), "{line}");
            assert!(line.contains("recording_worker"), "{line}");
        }
        assert!(output.contains("worker running"), "{output}");
        assert!(output.contains("worker cleaned up"), "{output}");
    }
}
