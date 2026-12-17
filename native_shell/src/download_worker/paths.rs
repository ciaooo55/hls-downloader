//! Task directories and publication paths.

use super::TaskSpec;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct TaskPaths {
    pub output: PathBuf,
    pub final_output: PathBuf,
    pub control: PathBuf,
    pub progress: PathBuf,
}

impl TaskPaths {
    pub fn for_task(task_id: &str, spec: &TaskSpec) -> Result<Self, String> {
        super::validate_filename(&spec.filename)?;
        let task_dir = Self::task_dir_for(task_id, spec)?;
        let root = Self::download_root(spec);
        let final_name = Self::output_filename(spec);
        let mut final_output = root.join(&final_name);
        if let Some(source) = spec.local_source_path.as_deref() {
            if let (Ok(source_canon), Ok(output_canon)) =
                (fs::canonicalize(source), fs::canonicalize(&final_output))
            {
                if source_canon == output_canon {
                    let source_name = Path::new(&final_name);
                    let stem = source_name
                        .file_stem()
                        .and_then(|value| value.to_str())
                        .unwrap_or("download");
                    let extension = source_name
                        .extension()
                        .and_then(|value| value.to_str())
                        .filter(|value| !value.is_empty());
                    let mut sequence = 2u64;
                    loop {
                        let candidate_name = match extension {
                            Some(extension) => format!("{stem} ({sequence}).{extension}"),
                            None => format!("{stem} ({sequence})"),
                        };
                        let candidate = root.join(candidate_name);
                        if !candidate.exists() {
                            final_output = candidate;
                            break;
                        }
                        sequence = sequence.saturating_add(1);
                    }
                }
            }
        }
        Ok(Self {
            output: task_dir.join("payload.downloading"),
            final_output,
            control: task_dir.join("control"),
            progress: task_dir.join("progress.json"),
        })
    }

    pub(crate) fn output_filename(spec: &TaskSpec) -> String {
        hls_client::media_ext::download_output_filename(
            &spec.filename,
            &spec.url,
            spec.resource_kind,
            !spec.audio_url.trim().is_empty(),
        )
    }

    pub(crate) fn output_filename_candidates(
        spec: &TaskSpec,
        hls_remux_ts_to_mp4: bool,
    ) -> Vec<String> {
        hls_client::media_ext::download_output_filename_candidates(
            &spec.filename,
            &spec.url,
            spec.resource_kind,
            !spec.audio_url.trim().is_empty(),
            hls_remux_ts_to_mp4,
        )
    }

    fn download_root(spec: &TaskSpec) -> PathBuf {
        if !spec.download_dir.trim().is_empty() {
            PathBuf::from(&spec.download_dir)
        } else if let Some(root) = std::env::var_os("HLS_V7_DOWNLOAD_DIR") {
            PathBuf::from(root)
        } else {
            PathBuf::from("downloads")
        }
    }

    /// The task's working directory, derived without touching the filesystem
    /// (unlike [`Self::for_task`], which may canonicalize a local source).
    pub(crate) fn task_dir_for(task_id: &str, spec: &TaskSpec) -> Result<PathBuf, String> {
        if task_id.is_empty() || task_id.contains(['/', '\\', ':']) || matches!(task_id, "." | "..")
        {
            return Err("invalid task directory identifier".into());
        }
        let work_root = if spec.work_dir.trim().is_empty() {
            Self::download_root(spec)
        } else {
            PathBuf::from(&spec.work_dir)
        };
        Ok(work_root.join(".hls-tasks").join(task_id))
    }

    pub fn prepare(&self) -> Result<(), String> {
        if let Some(parent) = self.output.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create task directory: {error}"))?;
        }
        if let Some(parent) = self.final_output.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create output directory: {error}"))?;
        }
        if !self.control.exists() {
            fs::write(&self.control, "run")
                .map_err(|error| format!("write task control: {error}"))?;
        }
        Ok(())
    }

    pub(super) fn prepare_start(&self) -> Result<(), String> {
        self.prepare()?;
        // 保留临时文件时，上次发布的标记不能用于本轮下载的崩溃恢复。
        match fs::remove_file(self.task_dir().join("published.path")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error.to_string())
            }
            _ => {}
        }
        super::clear_internal_teardown_control(&self.control);
        self.set_control("run")
    }

    pub fn set_control(&self, value: &str) -> Result<(), String> {
        // 运行中的任务同时更新进程内控制令牌；文件仍写入，供崩溃恢复和外部工具读取。
        crate::task_control::set(&self.control, value)
    }

    pub fn task_dir(&self) -> PathBuf {
        self.output
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.output.clone())
    }

    pub fn publish(&self) -> Result<(), String> {
        self.publish_with("overwrite", false).map(|_| ())
    }

    pub fn publish_with(&self, policy: &str, keep_temp: bool) -> Result<PathBuf, String> {
        crate::output_path::publish_file(&self.output, &self.final_output, policy, keep_temp)
    }
}
