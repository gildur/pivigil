use anyhow::{Context, Result};
use std::{
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::Path,
    time::{Duration, SystemTime},
};

pub fn prepare_recording(settings: &crate::config::Recording) -> Result<()> {
    if settings.enabled {
        prepare(&settings.output_dir)
    } else {
        Ok(())
    }
}

pub fn prepare(output_dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o750)
        .create(output_dir)
        .with_context(|| format!("create output directory {}", output_dir.display()))
}

pub fn free_bytes(path: &Path) -> Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes()).context("output path contains NUL")?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated and stat points to writable, correctly sized memory.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("query recording disk space");
    }
    // SAFETY: successful statvfs initialized stat.
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_bavail as u128 * stat.f_frsize as u128).min(u64::MAX as u128) as u64)
}

/// Expire regular MP4 files directly in a recorder's dedicated output directory.
/// Run on the recording worker so the active path cannot change during a sweep.
pub fn remove_expired_recordings(
    directory: &Path,
    active: Option<&Path>,
    retention: Duration,
    now: SystemTime,
) -> Result<()> {
    if retention.is_zero() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)
        .with_context(|| format!("scan recording directory {}", directory.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(path = %directory.display(), %error, "read retention entry failed");
                continue;
            }
        };
        let path = entry.path();
        if active == Some(path.as_path())
            || !path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
        {
            continue;
        }
        let result = (|| -> Result<()> {
            let metadata = fs::symlink_metadata(&path).context("read recording metadata")?;
            if !metadata.is_file() {
                return Ok(());
            }
            let modified = metadata
                .modified()
                .context("read recording modification time")?;
            let Ok(age) = now.duration_since(modified) else {
                return Ok(());
            };
            if age <= retention {
                return Ok(());
            }
            fs::remove_file(&path).context("remove expired recording")?;
            tracing::info!(
                path = %path.display(),
                age_seconds = age.as_secs(),
                retention_seconds = retention.as_secs(),
                "deleted expired recording"
            );
            Ok(())
        })();
        if let Err(error) = result {
            tracing::warn!(
                path = %path.display(),
                error = %format_args!("{error:#}"),
                "recording retention failed"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn disabled_retention_does_not_access_storage() {
        remove_expired_recordings(
            Path::new("/dev/null/unavailable"),
            None,
            Duration::ZERO,
            SystemTime::now(),
        )
        .unwrap();
    }

    #[test]
    fn retention_removes_only_expired_regular_mp4s_and_logs_each_deletion() {
        use std::{fs::File, os::unix::fs::symlink};

        let root = std::env::temp_dir().join(format!(
            "pivigil-retention-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        prepare(&root).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(10_000);
        let retention = Duration::from_secs(100);
        for (name, age) in [
            ("expired.mp4", 101),
            ("expired_001.MP4", 200),
            ("boundary.mp4", 100),
            ("recent.mp4", 99),
            ("active.mp4", 200),
            ("notes.txt", 200),
        ] {
            let path = root.join(name);
            fs::write(&path, name).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(age))
                .unwrap();
        }
        let future = root.join("future.mp4");
        fs::write(&future, b"future").unwrap();
        File::options()
            .write(true)
            .open(&future)
            .unwrap()
            .set_modified(now + Duration::from_secs(1))
            .unwrap();
        let nested = root.join("nested.mp4");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("expired.mp4"), b"nested").unwrap();
        symlink(root.join("notes.txt"), root.join("link.mp4")).unwrap();
        let active = root.join("active.mp4");
        let logs = crate::logging::tests::capture(None, || {
            remove_expired_recordings(&root, Some(&active), retention, now).unwrap();
        });
        assert!(!root.join("expired.mp4").exists());
        assert!(!root.join("expired_001.MP4").exists());
        for name in [
            "boundary.mp4",
            "recent.mp4",
            "active.mp4",
            "notes.txt",
            "future.mp4",
            "link.mp4",
        ] {
            assert!(root.join(name).exists(), "removed {name}");
        }
        assert!(nested.join("expired.mp4").exists());
        assert!(root.join("link.mp4").is_symlink());
        let deletions: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("deleted expired recording"))
            .collect();
        assert_eq!(deletions.len(), 2, "{logs}");
        for deletion in deletions {
            assert!(deletion.contains("INFO"), "{deletion}");
            assert!(deletion.contains("path="), "{deletion}");
            assert!(deletion.contains("age_seconds="), "{deletion}");
            assert!(deletion.contains("retention_seconds=100"), "{deletion}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disabled_recording_does_not_touch_output_storage() {
        let settings = crate::config::Recording {
            enabled: false,
            output_dir: "/dev/null/unavailable".into(),
            ..Default::default()
        };
        prepare_recording(&settings).unwrap();
    }

    #[test]
    fn preparing_storage_is_repeatable_and_only_creates_the_directory() {
        let root = std::env::temp_dir().join(format!(
            "pivigil-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        prepare(&root).unwrap();
        assert!(root.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        prepare(&root).unwrap();
        assert!(free_bytes(&root).unwrap() > 0);
        let recorded = root.join("2026-11-10_21-48-04.mp4");
        fs::write(&recorded, b"video").unwrap();
        prepare(&root).unwrap();
        assert_eq!(fs::read(&recorded).unwrap(), b"video");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
