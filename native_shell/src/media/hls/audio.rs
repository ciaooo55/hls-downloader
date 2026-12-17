//! Audio.

use super::*;

pub(super) struct LiveAudioRecorder {
    pub(super) control: PathBuf,
    pub(super) parent_control: PathBuf,
    pub(super) finishing: Arc<AtomicBool>,
    pub(super) handle: Option<std::thread::JoinHandle<Result<PathBuf, String>>>,
}

impl LiveAudioRecorder {
    pub(super) fn start_with_parent(
        uri: &str,
        headers: &HashMap<String, String>,
        proxy: &str,
        task_dir: &Path,
        parent_control: &Path,
        skip_ads: bool,
        concurrency: usize,
    ) -> Self {
        let control = task_dir.join("audio.control");
        let _ = crate::task_control::set(&control, "run")
            .or_else(|_| fs::write(&control, "run").map_err(|error| error.to_string()));
        let finishing = Arc::new(AtomicBool::new(false));
        let uri = uri.to_string();
        let headers = headers.clone();
        let proxy = proxy.to_string();
        let audio_dir = task_dir.join("audio");
        let thread_control = control.clone();
        let thread_parent = parent_control.to_path_buf();
        let thread_finishing = Arc::clone(&finishing);
        let network_scope = media_network_scope();
        let network_policy = crate::net_policy::current_network_policy();
        let replay = crate::credentials::scoped_replay_json();
        let mut throttle = crate::net_policy::current_throttle_context().unwrap_or_default();
        // 保留主任务的限速/配额，但子请求须读取音轨自己的取消信号，否则 Drop 会等到网络超时。
        throttle.control = thread_control.clone();
        let handle = std::thread::spawn(move || {
            let _reg = crate::task_control::register(&thread_control);
            let _network = set_media_network_scope(network_scope);
            crate::net_policy::with_network_policy(network_policy, || {
                crate::net_policy::with_throttle_context(Some(throttle), || {
                    crate::with_replay_json(&replay, || {
                        let _ = set_media_network_scope(Some(entry_network_scope(&uri, &proxy)));
                        crate::media::with_media_headers(&uri, &headers, || {
                            download_hls_scoped_with_control(
                                &uri,
                                &headers,
                                &proxy,
                                &audio_dir,
                                LiveControl {
                                    control: &thread_control,
                                    parent_control: (!thread_parent.as_os_str().is_empty())
                                        .then_some(thread_parent.as_path()),
                                    finishing: Some(&thread_finishing),
                                },
                                HlsDownloadOptions {
                                    live: true,
                                    download_subtitles: false,
                                    skip_ads,
                                    concurrency: concurrency.max(1),
                                    ..HlsDownloadOptions::default()
                                },
                                false,
                                |_| Ok(()),
                            )
                        })
                    })
                })
            })
        });
        Self {
            control,
            parent_control: parent_control.to_path_buf(),
            finishing,
            handle: Some(handle),
        }
    }

    pub(super) fn check_parent_abort(&self) -> Option<(&'static str, &'static str)> {
        if self.parent_control.as_os_str().is_empty() {
            return None;
        }
        match read_control(&self.parent_control).as_str() {
            "cancel" => Some(("cancel", "canceled")),
            "pause" => Some(("pause", "paused")),
            _ => None,
        }
    }

    pub(super) fn propagate_parent_abort(
        &self,
        handle: std::thread::JoinHandle<Result<PathBuf, String>>,
        control_word: &str,
    ) {
        self.finishing.store(false, Ordering::SeqCst);
        let _ = crate::task_control::set(&self.control, control_word)
            .or_else(|_| fs::write(&self.control, control_word).map_err(|error| error.to_string()));
        let _ = handle.join();
    }

    pub(super) fn finish(&mut self) -> Result<Option<PathBuf>, String> {
        let Some(handle) = self.handle.take() else {
            return Ok(None);
        };
        if let Some((control_word, err_word)) = self.check_parent_abort() {
            self.propagate_parent_abort(handle, control_word);
            return Err(err_word.into());
        }
        self.finishing.store(true, Ordering::SeqCst);
        let _ = crate::task_control::set(&self.control, "cancel")
            .or_else(|_| fs::write(&self.control, "cancel").map_err(|error| error.to_string()));
        while !handle.is_finished() {
            if let Some((control_word, err_word)) = self.check_parent_abort() {
                self.propagate_parent_abort(handle, control_word);
                return Err(err_word.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if let Some((control_word, err_word)) = self.check_parent_abort() {
            self.finishing.store(false, Ordering::SeqCst);
            let _ = crate::task_control::set(&self.control, control_word).or_else(|_| {
                fs::write(&self.control, control_word).map_err(|error| error.to_string())
            });
            let _ = handle.join();
            return Err(err_word.into());
        }
        match handle
            .join()
            .map_err(|_| "HLS live audio worker panicked".to_string())?
        {
            Ok(path) => Ok(Some(path)),
            Err(error) if error == "未录制到任何直播分片" || error == "finish" => {
                let _ = fs::remove_dir_all(self.control.with_file_name("audio"));
                let _ = fs::remove_file(&self.control);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

impl Drop for LiveAudioRecorder {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.finishing.store(false, Ordering::SeqCst);
            let stop_word = if !self.parent_control.as_os_str().is_empty()
                && read_control(&self.parent_control) == "pause"
            {
                "pause"
            } else {
                "cancel"
            };
            let _ = crate::task_control::set(&self.control, stop_word).or_else(|_| {
                fs::write(&self.control, stop_word).map_err(|error| error.to_string())
            });
            let _ = handle.join();
        }
    }
}
