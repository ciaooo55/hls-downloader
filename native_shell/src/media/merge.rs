use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock, RwLock};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct HlsDemuxerSupport {
    extension_picky: bool,
    max_reload: bool,
    m3u8_hold_counters: bool,
}

fn probe_hls_demuxer_support(program: &std::ffi::OsStr) -> HlsDemuxerSupport {
    static SUPPORT: OnceLock<Mutex<std::collections::HashMap<PathBuf, HlsDemuxerSupport>>> =
        OnceLock::new();
    let mut cache = SUPPORT
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *cache.entry(PathBuf::from(program)).or_insert_with(|| {
        let mut probe = Command::new(program);
        probe.args(["-hide_banner", "-h", "demuxer=hls"]);
        probe.stdin(Stdio::null());
        probe.stdout(Stdio::piped());
        probe.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            probe.creation_flags(0x08000000);
        }
        probe
            .spawn()
            .and_then(|child| {
                crate::job_object::assign_child(&child);
                child.wait_with_output()
            })
            .ok()
            .filter(|output| output.status.success())
            .map(|output| parse_hls_demuxer_support(&output.stdout, &output.stderr))
            .unwrap_or_default()
    })
}

pub(crate) fn hls_input_options(command: &mut Command) {
    let support = probe_hls_demuxer_support(command.get_program());
    command.args(hls_input_args(support.extension_picky));
}

fn hls_local_merge_input_options(command: &mut Command) {
    let support = probe_hls_demuxer_support(command.get_program());
    command.args(hls_local_merge_args(support));
}

fn parse_hls_demuxer_support(stdout: &[u8], stderr: &[u8]) -> HlsDemuxerSupport {
    HlsDemuxerSupport {
        extension_picky: has_extension_picky(stdout) || has_extension_picky(stderr),
        max_reload: has_hls_int_option(stdout, "-max_reload")
            || has_hls_int_option(stderr, "-max_reload"),
        m3u8_hold_counters: has_hls_int_option(stdout, "-m3u8_hold_counters")
            || has_hls_int_option(stderr, "-m3u8_hold_counters"),
    }
}

fn has_extension_picky(help: &[u8]) -> bool {
    String::from_utf8_lossy(help)
        .lines()
        .any(|line| line.split_whitespace().next() == Some("-extension_picky"))
}

fn has_hls_int_option(help: &[u8], option: &str) -> bool {
    String::from_utf8_lossy(help).lines().any(|line| {
        let mut tokens = line.split_whitespace();
        tokens.next() == Some(option) && tokens.next() == Some("<int>")
    })
}

fn hls_input_args(extension_picky: bool) -> &'static [&'static str] {
    if extension_picky {
        &["-allowed_extensions", "ALL", "-extension_picky", "0"]
    } else {
        &["-allowed_extensions", "ALL"]
    }
}

fn hls_local_merge_args(support: HlsDemuxerSupport) -> Vec<&'static str> {
    let mut args = vec!["-f", "hls", "-allowed_extensions", "ALL"];
    if support.extension_picky {
        args.extend_from_slice(&["-extension_picky", "0"]);
    }
    if support.max_reload {
        args.extend_from_slice(&["-max_reload", "1"]);
    }
    if support.m3u8_hold_counters {
        args.extend_from_slice(&["-m3u8_hold_counters", "2"]);
    }
    args
}

pub fn concat_files(inputs: &[PathBuf], output: &Path) -> Result<(), String> {
    if inputs.is_empty() {
        return Err("no segments to concatenate".into());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staged = output.with_file_name(format!(".hls-concat-{}-{stamp}.tmp", std::process::id()));
    let mut dest = fs::File::create_new(&staged).map_err(|error| error.to_string())?;
    let result = (|| {
        for input in inputs {
            let mut source = fs::File::open(input).map_err(|error| error.to_string())?;
            std::io::copy(&mut source, &mut dest).map_err(|error| error.to_string())?;
        }
        dest.sync_all().map_err(|error| error.to_string())?;
        drop(dest);
        // Keep the old output and any aliased input intact until every copy succeeds.
        crate::atomic_replace::replace_file(&staged, output).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

fn configured_ffmpeg() -> &'static RwLock<Option<PathBuf>> {
    static CONFIGURED: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    CONFIGURED.get_or_init(|| RwLock::new(None))
}

pub fn set_configured_ffmpeg(path: Option<PathBuf>) {
    *configured_ffmpeg()
        .write()
        .unwrap_or_else(|error| error.into_inner()) = path;
}

pub fn locate_ffmpeg() -> Option<PathBuf> {
    if let Some(path) = configured_ffmpeg()
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .filter(|path| path.is_file())
    {
        return Some(path.clone());
    }
    if let Ok(path) = std::env::var("HLS_FFMPEG") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["ffmpeg.exe", "ffmpeg", "bin/ffmpeg.exe", "bin/ffmpeg"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    which("ffmpeg")
}

fn merge_output_args(faststart: bool) -> &'static [&'static str] {
    if faststart {
        &[
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-dn",
            "-sn",
            "-c",
            "copy",
            "-strict",
            "-2",
            "-movflags",
            "+faststart",
        ]
    } else {
        &[
            "-map", "0:v?", "-map", "0:a?", "-dn", "-sn", "-c", "copy", "-strict", "-2",
        ]
    }
}

pub(crate) fn merge_with_ffmpeg_opts(
    task_dir: &Path,
    output: &Path,
    control: &Path,
    faststart: bool,
) -> Result<(), String> {
    let playlist = task_dir.join("local.m3u8");
    let ffmpeg = locate_ffmpeg().ok_or_else(|| "ffmpeg not found".to_string())?;
    let input = if playlist.exists() {
        playlist
    } else {
        return Err("local playlist missing for ffmpeg mux".into());
    };
    let mut command = Command::new(ffmpeg);
    command.args([
        "-y",
        "-nostdin",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file",
    ]);
    // 清单由本程序生成，仅引用已下载的本地分片；站点后缀可能是 jpeg/bin。
    hls_local_merge_input_options(&mut command);
    command
        .arg("-i")
        .arg(&input)
        .args(merge_output_args(faststart));
    run_ffmpeg_to_output(
        &mut command,
        output,
        &task_dir.join("ffmpeg-merge.log"),
        control,
    )
}

/// Rewraps a concatenated MPEG-TS stream as MP4 without re-encoding (stream
/// copy; data and bitmap-subtitle streams, which MP4 cannot carry, are dropped).
pub(crate) fn remux_ts_to_mp4_opts(
    input: &Path,
    output: &Path,
    control: &Path,
    faststart: bool,
) -> Result<(), String> {
    let ffmpeg = locate_ffmpeg().ok_or_else(|| "ffmpeg not found".to_string())?;
    let mut command = Command::new(ffmpeg);
    command
        .args(["-y", "-nostdin", "-loglevel", "error", "-f", "mpegts", "-i"])
        .arg(input)
        .args(["-map", "0:v?", "-map", "0:a?", "-dn", "-sn", "-c", "copy"]);
    if faststart {
        command.args(["-movflags", "+faststart"]);
    }
    run_ffmpeg_to_output(
        &mut command,
        output,
        &output.with_extension("remux.log"),
        control,
    )
}

pub(crate) fn mux_av_with_offset(
    video: &Path,
    audio: Option<&Path>,
    subtitles: &[PathBuf],
    output: &Path,
    control: &Path,
    audio_offset: f64,
) -> Result<(), String> {
    if !audio_offset.is_finite() {
        return Err("invalid audio/video presentation offset".into());
    }
    if audio.is_none() && subtitles.is_empty() {
        if video != output {
            concat_files(&[video.to_path_buf()], output)?;
        }
        return Ok(());
    }
    let ffmpeg = locate_ffmpeg().ok_or_else(|| "ffmpeg not found".to_string())?;
    let mut command = Command::new(ffmpeg);
    command.args(["-y", "-nostdin", "-loglevel", "error"]);
    mux_input_args(&mut command, video, audio, subtitles, audio_offset);
    for arg in mux_map_args(audio.is_some(), subtitles.len()) {
        command.arg(arg);
    }
    command.args(["-c", "copy"]);
    if !subtitles.is_empty() {
        command.args(["-c:s", "mov_text"]);
    }
    command.args(["-movflags", "+faststart", "-strict", "-2"]);
    run_ffmpeg_to_output(
        &mut command,
        output,
        &output.with_extension("ffmpeg.log"),
        control,
    )
}

fn mux_input_args(
    command: &mut Command,
    video: &Path,
    audio: Option<&Path>,
    subtitles: &[PathBuf],
    audio_offset: f64,
) {
    if audio.is_some() && audio_offset < 0.0 {
        command.args(["-itsoffset", &format!("{:.9}", -audio_offset)]);
    }
    let media_input = [
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        super::SINGLE_FILE_DEMUXERS,
        "-i",
    ];
    command.args(media_input).arg(video);
    if let Some(audio) = audio {
        if audio_offset > 0.0 {
            command.args(["-itsoffset", &format!("{audio_offset:.9}")]);
        }
        command.args(media_input).arg(audio);
    }
    for subtitle in subtitles {
        command
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "webvtt,srt,ass",
                "-i",
            ])
            .arg(subtitle);
    }
}

pub(crate) fn run_ffmpeg_to_output(
    command: &mut Command,
    output: &Path,
    log_path: &Path,
    control: &Path,
) -> Result<(), String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut name = std::ffi::OsString::from(format!(".hls-mux-{}-{stamp}", std::process::id()));
    // FFmpeg 根据后缀选择封装格式，暂存文件必须保留原输出后缀。
    if let Some(extension) = output.extension() {
        name.push(".");
        name.push(extension);
    }
    let staged = output.with_file_name(name);
    drop(fs::File::create_new(&staged).map_err(|error| error.to_string())?);
    let result = (|| {
        run_ffmpeg(command.arg(&staged), log_path, control)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&staged)
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        let action = fs::read_to_string(control).unwrap_or_default();
        match action.trim() {
            "pause" => return Err("paused".into()),
            "cancel" => return Err("canceled".into()),
            _ => {}
        }
        // 子进程已退出且暂存文件已关闭，成功前不覆盖旧成品或源轨道。
        crate::atomic_replace::replace_file(&staged, output).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

fn run_ffmpeg(command: &mut Command, log_path: &Path, control: &Path) -> Result<(), String> {
    // 写入文件避免后台 Core 的诊断管道关闭后丢失真正的合流错误。
    let log = fs::File::create(log_path).map_err(|error| error.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("ffmpeg 启动失败: {error}"))?;
    crate::job_object::assign_child(&child);
    let stderr = child.stderr.take().ok_or("ffmpeg stderr 不可用")?;
    let logging = match std::thread::Builder::new()
        .name("ffmpeg-log".into())
        .spawn(move || capture_ffmpeg_log(stderr, log))
    {
        Ok(worker) => worker,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("ffmpeg 日志读取启动失败: {error}"));
        }
    };
    let result = loop {
        let action = fs::read_to_string(control).unwrap_or_default();
        if matches!(action.trim(), "pause" | "cancel") {
            let _ = child.kill();
            let _ = child.wait();
            break Err(if action.trim() == "pause" {
                "paused"
            } else {
                "canceled"
            }
            .into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("ffmpeg 状态读取失败: {error}"));
            }
        }
    };
    let log_result = logging
        .join()
        .map_err(|_| "ffmpeg 日志读取线程失败".to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
    let status = result?;
    if let Err(error) = log_result {
        crate::record_runtime_log("merge_diagnostic_failed", serde_json::json!({}));
        let _ = writeln!(std::io::stderr(), "ffmpeg 日志保存失败: {error}");
    }
    if status.success() {
        Ok(())
    } else {
        let mut log = fs::File::open(log_path).map_err(|error| error.to_string())?;
        let size = log.metadata().map_err(|error| error.to_string())?.len();
        log.seek(SeekFrom::Start(size.saturating_sub(4096)))
            .map_err(|error| error.to_string())?;
        let mut tail = Vec::new();
        log.read_to_end(&mut tail)
            .map_err(|error| error.to_string())?;
        Err(format!(
            "ffmpeg 合流失败 ({status}): {}；完整日志: {}",
            String::from_utf8_lossy(&tail).trim(),
            log_path.display()
        ))
    }
}

fn capture_ffmpeg_log(mut source: impl Read, mut file: fs::File) -> std::io::Result<()> {
    const LIMIT: usize = 1024 * 1024;
    const TAIL: usize = 4096;
    let mut buffer = [0; 8192];
    let mut written = 0;
    let mut tail = Vec::new();
    let mut write_error = None;
    let mut truncated = false;
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        tail.extend_from_slice(&buffer[..count]);
        if tail.len() > TAIL {
            tail.drain(..tail.len() - TAIL);
        }
        let keep = count.min(LIMIT - written);
        if keep < count {
            truncated = true;
        }
        if keep > 0 && write_error.is_none() {
            if let Err(error) = file.write_all(&buffer[..keep]) {
                write_error = Some(error);
            }
        }
        written += keep;
        // 即使日志盘写失败也持续读 stderr，不能让 FFmpeg 卡在满管道上。
    }
    if let Some(error) = write_error {
        return Err(error);
    }
    if truncated {
        let marker = b"\n[log truncated; final stderr follows]\n";
        file.seek(SeekFrom::Start((LIMIT - tail.len() - marker.len()) as u64))?;
        file.write_all(marker)?;
        file.write_all(&tail)?;
    }
    file.flush()
}

fn mux_map_args(has_external_audio: bool, subtitle_count: usize) -> Vec<String> {
    let mut args = vec!["-map".into(), "0:v:0?".into(), "-map".into()];
    if has_external_audio {
        args.push("1:a:0".into());
    } else {
        args.push("0:a:0?".into());
    }
    let first_subtitle_input = if has_external_audio { 2 } else { 1 };
    for index in 0..subtitle_count {
        args.push("-map".into());
        args.push(format!("{}:s:0", first_subtitle_input + index));
    }
    args
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let exe = dir.join(format!("{name}.exe"));
        if exe.is_file() {
            return Some(exe);
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
