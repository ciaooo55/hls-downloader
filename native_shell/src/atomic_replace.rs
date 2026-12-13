//! Atomic file replacement with bounded retries for transient Windows locks.

use std::io;
use std::thread;
use std::time::Duration;

/// Write a small staging file durably before publishing it by rename.
pub(crate) fn write_staged(
    path: &std::path::Path,
    bytes: &[u8],
    options: &mut std::fs::OpenOptions,
) -> io::Result<()> {
    use std::io::Write;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_WRITE_THROUGH);
    }
    let mut file = options.write(true).open(path)?;
    let result = (|| {
        file.write_all(bytes)?;
        #[cfg(not(windows))]
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Rename within one filesystem, replacing the destination only on success.
pub(crate) fn replace_file(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> io::Result<()> {
    move_file_inner(source, destination, true)
}

/// Move within one filesystem without overwriting an existing destination file.
pub(crate) fn move_file_exclusive(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> io::Result<()> {
    move_file_inner(source, destination, false)
}

fn move_file_inner(
    source: &std::path::Path,
    destination: &std::path::Path,
    allow_overwrite: bool,
) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let source: Vec<u16> = extended_path(source)?
            .encode_wide()
            .chain(Some(0))
            .collect();
        let destination: Vec<u16> = extended_path(destination)?
            .encode_wide()
            .chain(Some(0))
            .collect();
        let flags = if allow_overwrite {
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
        } else {
            MOVEFILE_WRITE_THROUGH
        };
        replace_with_retry(|| {
            // SAFETY: `extended_path` rejects embedded NUL code units, and both `source`
            // and `destination` are NUL-terminated UTF-16 buffers that outlive each
            // synchronous `MoveFileExW` call inside this retry closure.
            let moved = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
            if moved == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }
    #[cfg(not(windows))]
    {
        if allow_overwrite {
            std::fs::rename(source, destination)
        } else {
            std::fs::hard_link(source, destination)?;
            std::fs::remove_file(source)
        }
    }
}

#[cfg(windows)]
fn extended_path(path: &std::path::Path) -> io::Result<std::ffi::OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    let absolute = std::path::absolute(path)?;
    let mut components = absolute.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute",
        ));
    };
    match prefix.kind() {
        Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _) => {
            Ok(absolute.into_os_string())
        }
        Prefix::Disk(_) => {
            let mut result = std::ffi::OsString::from(r"\\?\");
            result.push(absolute);
            Ok(result)
        }
        Prefix::UNC(_, _) => {
            let mut result = std::ffi::OsString::from(r"\\?\UNC\");
            let tail: Vec<u16> = absolute.as_os_str().encode_wide().skip(2).collect();
            result.push(std::ffi::OsString::from_wide(&tail));
            Ok(result)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported filesystem path",
        )),
    }
}

/// 退避重试的总次数。20 次 × 10ms 约 200ms，足够杀软的一次扫描让出句柄。
const MAX_ATTEMPTS: u32 = 20;
/// 每次重试间隔。
const RETRY_BACKOFF: Duration = Duration::from_millis(10);

/// 值得重试的 Windows 错误码：拒绝访问 / 共享冲突。二者都表示"文件正被占用"，
/// 是瞬时状态而非调用方错误。
fn is_transiently_locked(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32))
}

/// 对"瞬时占用"退避重试的原子替换。
///
/// `move_once` 是平台各自的一次移动尝试（Windows 的 MoveFileExW、其它平台的 rename）。
/// 非瞬时错误立即返回，不做无谓等待；瞬时错误退避到 [`MAX_ATTEMPTS`] 次为止。
pub(crate) fn replace_with_retry(mut move_once: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for attempt in 0..MAX_ATTEMPTS {
        match move_once() {
            Ok(()) => return Ok(()),
            Err(error) => {
                let last = attempt + 1 == MAX_ATTEMPTS;
                if last || !is_transiently_locked(&error) {
                    return Err(error);
                }
                thread::sleep(RETRY_BACKOFF);
            }
        }
    }
    unreachable!("循环在最后一次尝试必然 return")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn verbatim_paths_cannot_truncate_a_win32_rename() {
        let path = std::path::Path::new("\\\\?\\C:\\target\0suffix");
        assert_eq!(
            extended_path(path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(windows)]
    #[test]
    fn extended_paths_preserve_unc_and_verbatim_names() {
        for (path, expected) in [
            (r"C:\folder\file", r"\\?\C:\folder\file"),
            (
                r"\\server\share\folder\file",
                r"\\?\UNC\server\share\folder\file",
            ),
            (r"\\?\C:\folder\file", r"\\?\C:\folder\file"),
        ] {
            assert_eq!(extended_path(std::path::Path::new(path)).unwrap(), expected);
        }
        let relative = extended_path(std::path::Path::new("relative-file")).unwrap();
        assert!(relative.to_string_lossy().starts_with(r"\\?\"));
    }

    #[cfg(windows)]
    #[test]
    fn shared_atomic_writers_replace_files_beyond_max_path() {
        let root = std::env::temp_dir().join(format!("hls-long-atomic-{}", std::process::id()));
        let mut directory = root.clone();
        for _ in 0..6 {
            directory.push(format!("deep-{}", "测".repeat(35)));
        }
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("checkpoint.tmp");
        let destination = directory.join("checkpoint.json");
        std::fs::write(&source, "first").unwrap();
        replace_file(&source, &destination).unwrap();
        std::fs::write(&source, "second").unwrap();
        replace_file(&source, &destination).unwrap();
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "second");
        let error = replace_file(&source, &destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "second");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn succeeds_on_the_first_attempt_without_sleeping() {
        let mut calls = 0;
        replace_with_retry(|| {
            calls += 1;
            Ok(())
        })
        .expect("一次成功不该失败");
        assert_eq!(calls, 1, "成功路径不该重试");
    }

    #[test]
    fn retries_transient_lock_and_then_succeeds() {
        // 复现真实场景：前两次撞上"文件被占用"，第三次成功。
        let mut calls = 0;
        let started = std::time::Instant::now();
        replace_with_retry(|| {
            calls += 1;
            if calls < 3 {
                return Err(io::Error::from_raw_os_error(32)); // ERROR_SHARING_VIOLATION
            }
            Ok(())
        })
        .expect("瞬时占用重试后应成功");
        assert_eq!(calls, 3, "应该在第三次成功");
        // 两次退避 = 20ms，留出下限以防有人把退避删了测试却不红。
        assert!(
            started.elapsed() >= Duration::from_millis(18),
            "退避被跳过了？"
        );
    }

    #[test]
    fn gives_up_after_the_attempt_budget() {
        let mut calls = 0;
        let error = replace_with_retry(|| {
            calls += 1;
            Err(io::Error::from_raw_os_error(5)) // ERROR_ACCESS_DENIED
        })
        .expect_err("一直占用最终必须失败，不能无限重试");
        assert_eq!(calls, MAX_ATTEMPTS as usize, "必须用完整个预算");
        assert_eq!(
            error.raw_os_error(),
            Some(5),
            "要把最后一次的系统错误抛出去"
        );
    }

    #[test]
    fn a_permanent_error_fails_immediately_without_burning_the_budget() {
        // 路径不存在这类错误重试 20 次毫无意义，只是让用户多等 200ms。
        let mut calls = 0;
        let error = replace_with_retry(|| {
            calls += 1;
            Err(io::Error::from_raw_os_error(3)) // ERROR_PATH_NOT_FOUND
        })
        .expect_err("非瞬时错误必须失败");
        assert_eq!(calls, 1, "非瞬时错误不该重试");
        assert_eq!(error.raw_os_error(), Some(3));
    }

    #[test]
    fn both_lock_error_codes_are_treated_as_transient() {
        for code in [5u32, 32] {
            assert!(
                is_transiently_locked(&io::Error::from_raw_os_error(code as i32)),
                "错误码 {code} 应视为瞬时占用"
            );
        }
        for code in [2u32, 3, 87] {
            assert!(
                !is_transiently_locked(&io::Error::from_raw_os_error(code as i32)),
                "错误码 {code} 是永久错误，不应重试"
            );
        }
    }

    #[test]
    fn move_file_exclusive_rejects_existing_destination_without_overwriting() {
        let root = std::env::temp_dir().join(format!(
            "hls-exclusive-move-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let src1 = root.join("src1.tmp");
        let dst = root.join("final.bin");
        std::fs::write(&src1, b"first").unwrap();
        move_file_exclusive(&src1, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"first");
        assert!(!src1.exists());

        let src2 = root.join("src2.tmp");
        std::fs::write(&src2, b"second").unwrap();
        let err = move_file_exclusive(&src2, &dst).unwrap_err();
        assert!(
            err.kind() == io::ErrorKind::AlreadyExists
                || matches!(err.raw_os_error(), Some(80 | 183)),
            "expected AlreadyExists, got: {err:?}"
        );
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"first",
            "existing destination must never be overwritten"
        );
        assert!(
            src2.exists(),
            "source payload must remain intact on conflict"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
