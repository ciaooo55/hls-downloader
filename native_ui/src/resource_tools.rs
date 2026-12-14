use crate::{file_dialogs, native_window, ResourceRow, ResourceToolsWindow, WorkbenchWindow};
use hls_client::{
    CoreCommand, CoreEvent, CorePipeRequest, CorePipeResponse, CrawlProject, CrawlRequest,
    CrawlSpec, EventEnvelope, HarvestCandidate, ResourceKind, TaskSpec,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    rc::Rc,
    time::{Duration, Instant},
};

pub struct ResourceTools {
    pub window: ResourceToolsWindow,
    rows: Rc<VecModel<ResourceRow>>,
    queues: RefCell<Vec<hls_client::QueueProfile>>,
    seen: RefCell<VecDeque<u64>>,
    projects: RefCell<Vec<CrawlProject>>,
    harvest: RefCell<Vec<HarvestCandidate>>,
    pending: Cell<Option<u64>>,
    creating_project: Cell<bool>,
    listing_projects: Cell<bool>,
    refresh_pending: Cell<Option<u64>>,
    next_refresh: Cell<Instant>,
    rendered_project_id: RefCell<String>,
    request: Rc<dyn Fn(CorePipeRequest) -> bool>,
    batch: Rc<dyn Fn(Vec<CoreCommand>) -> bool>,
    id: Rc<dyn Fn() -> u64>,
}

fn crawl_status(status: &str) -> &str {
    match status {
        "discovering" => "正在发现资源",
        "ready" => "已就绪",
        "paused" => "已暂停",
        other => other,
    }
}

impl ResourceTools {
    pub fn keeps_ui_alive(&self) -> bool {
        self.window.window().is_visible() || self.pending.get().is_some()
    }

    pub fn new(
        mode: &str,
        directory: &str,
        parent: &WorkbenchWindow,
        request: Rc<dyn Fn(CorePipeRequest) -> bool>,
        batch: Rc<dyn Fn(Vec<CoreCommand>) -> bool>,
        id: Rc<dyn Fn() -> u64>,
    ) -> Result<Rc<Self>, slint::PlatformError> {
        let window = ResourceToolsWindow::new()?;
        window.set_mode(mode.into());
        window.set_output_dir(directory.into());
        native_window::inherit_appearance(&window, parent);
        let rows = Rc::new(VecModel::default());
        window.set_rows(ModelRc::from(rows.clone()));
        let default_queues = crate::queue_editor::ordered_profiles(&[]);
        window.set_queue_names(ModelRc::new(VecModel::from(
            crate::queue_editor::queue_option_names(&default_queues),
        )));
        window.set_queue_index(crate::queue_editor::queue_index_for_id(
            &default_queues,
            hls_client::DEFAULT_QUEUE_ID,
        ));
        let this = Rc::new(Self {
            window,
            rows,
            queues: RefCell::new(default_queues),
            seen: RefCell::new(VecDeque::new()),
            projects: RefCell::new(Vec::new()),
            harvest: RefCell::new(Vec::new()),
            pending: Cell::new(None),
            creating_project: Cell::new(false),
            listing_projects: Cell::new(false),
            refresh_pending: Cell::new(None),
            next_refresh: Cell::new(Instant::now()),
            rendered_project_id: RefCell::new(String::new()),
            request,
            batch,
            id,
        });
        let weak = Rc::downgrade(&this);
        this.window.on_action(move |action| {
            if let Some(this) = weak.upgrade() {
                if let Err(error) = this.action(&action) {
                    this.window.set_status_tone("warning".into());
                    this.window.set_status(error.into());
                }
            }
        });
        let weak = Rc::downgrade(&this);
        this.window.on_toggle(move |id, selected| {
            if let Some(this) = weak.upgrade() {
                if let Some(index) = this.rows.iter().position(|row| row.id == id) {
                    if let Some(mut row) = this.rows.row_data(index) {
                        row.selected = selected;
                        this.rows.set_row_data(index, row);
                    }
                }
            }
        });
        let weak = Rc::downgrade(&this);
        this.window.on_select_project(move |index| {
            if let Some(this) = weak.upgrade() {
                this.window.set_project_index(index);
                this.render_project();
                this.next_refresh.set(Instant::now());
            }
        });
        let weak = Rc::downgrade(&this);
        this.window.on_queue_selected(move |index| {
            if let Some(this) = weak.upgrade() {
                let queue_id = crate::queue_editor::queue_id_at(&this.queues.borrow(), index);
                this.window.set_queue_id(queue_id.into());
            }
        });
        if mode == "crawl" {
            if let Err(error) = this.action("list") {
                this.window.set_status_tone("error".into());
                this.window.set_status(error.into());
            }
        }
        Ok(this)
    }

    pub fn set_queues(&self, profiles: &[hls_client::QueueProfile]) {
        let ordered = crate::queue_editor::ordered_profiles(profiles);
        let names = crate::queue_editor::queue_option_names(&ordered);
        let current = self.window.get_queue_id().to_string();
        let index = crate::queue_editor::queue_index_for_id(&ordered, &current);
        let resolved_id = crate::queue_editor::queue_id_at(&ordered, index);
        *self.queues.borrow_mut() = ordered;
        self.window
            .set_queue_names(ModelRc::new(VecModel::from(names)));
        self.window.set_queue_index(index);
        self.window.set_queue_id(resolved_id.into());
    }

    fn send(&self, request: CorePipeRequest, id: u64) -> bool {
        if (self.request)(request) {
            self.pending.set(Some(id));
            self.window.set_busy(true);
            self.window.set_status("".into());
            true
        } else {
            self.window.set_status_tone("error".into());
            self.window.set_status("命令队列已满，请稍后重试".into());
            false
        }
    }
    fn command(&self, command: CoreCommand) {
        let id = (self.id)();
        self.send(
            CorePipeRequest::Command {
                request_id: id,
                command,
            },
            id,
        );
    }
    fn chosen(&self) -> HashSet<usize> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.selected.then_some(index))
            .collect()
    }

    pub fn poll(&self) {
        if self.window.get_mode() != "crawl"
            || !self.window.window().is_visible()
            || self.window.get_creating()
            || self.pending.get().is_some()
            || self.refresh_pending.get().is_some()
            || Instant::now() < self.next_refresh.get()
        {
            return;
        }
        let Some(project_id) = self
            .projects
            .borrow()
            .get(self.window.get_project_index().max(0) as usize)
            .map(|p| p.id.clone())
        else {
            return;
        };
        let id = (self.id)();
        if (self.request)(CorePipeRequest::Crawl {
            request_id: id,
            request: CrawlRequest::Get { project_id },
        }) {
            self.refresh_pending.set(Some(id));
        }
        self.next_refresh
            .set(Instant::now() + Duration::from_secs(1));
    }

    fn action(&self, action: &str) -> Result<(), String> {
        if action == "close" {
            let _ = self.window.hide();
            return Ok(());
        }
        if self.window.get_busy() {
            return Ok(());
        }
        let mode = self.window.get_mode();
        let source = self.window.get_source().trim().to_owned();
        match action {
            "file" => {
                if let Some(path) = file_dialogs::files(
                    native_window::hwnd(self.window.window()),
                    file_dialogs::FileDialog::OpenFile,
                )?
                .first()
                {
                    self.window.set_source(path.clone().into());
                }
            }
            "folder" => {
                if let Some(path) = file_dialogs::folder(
                    native_window::hwnd(self.window.window()),
                    self.window.get_output_dir().as_str(),
                )? {
                    self.window.set_output_dir(path.into());
                }
            }
            "new_project" => {
                self.window.set_creating(true);
                self.rows.set_vec(Vec::new());
            }
            "select_all" | "select_none" => {
                for index in 0..self.rows.row_count() {
                    if let Some(mut row) = self.rows.row_data(index) {
                        row.selected = action == "select_all";
                        self.rows.set_row_data(index, row);
                    }
                }
            }
            "inspect" | "list" | "pause" | "resume" | "sync" | "probe" | "download" => {
                let id = (self.id)();
                if mode == "crawl" {
                    let selected = self
                        .projects
                        .borrow()
                        .get(self.window.get_project_index().max(0) as usize)
                        .map(|p| p.id.clone());
                    let request = match action {
                        "list" => selected.map_or(CrawlRequest::List, |project_id| {
                            CrawlRequest::Get { project_id }
                        }),
                        "inspect" => CrawlRequest::Create {
                            spec: self.crawl_spec()?,
                        },
                        "pause" => CrawlRequest::Pause {
                            project_id: selected.ok_or("请选择项目")?,
                        },
                        "resume" => CrawlRequest::Resume {
                            project_id: selected.ok_or("请选择项目")?,
                        },
                        "sync" => CrawlRequest::Sync {
                            project_id: selected.ok_or("请选择项目")?,
                        },
                        "download" => {
                            let chosen = self.chosen();
                            if chosen.is_empty() {
                                return Err("请选择资源".into());
                            }
                            let projects = self.projects.borrow();
                            let project = projects
                                .get(self.window.get_project_index().max(0) as usize)
                                .ok_or("请选择项目")?;
                            CrawlRequest::Enqueue {
                                project_id: project.id.clone(),
                                urls: project
                                    .resources
                                    .iter()
                                    .enumerate()
                                    .filter(|(index, _)| chosen.contains(index))
                                    .map(|(_, r)| r.url.clone())
                                    .collect(),
                            }
                        }
                        _ => return Ok(()),
                    };
                    let listing = matches!(request, CrawlRequest::List);
                    if self.send(
                        CorePipeRequest::Crawl {
                            request_id: id,
                            request,
                        },
                        id,
                    ) {
                        self.creating_project.set(action == "inspect");
                        self.listing_projects.set(listing);
                    }
                } else if mode == "zip" {
                    if source.is_empty() {
                        return Err("请输入 ZIP 路径或地址".into());
                    }
                    self.send(
                        CorePipeRequest::PreviewZip {
                            request_id: id,
                            source,
                        },
                        id,
                    );
                } else if action == "download" {
                    let chosen = self.chosen();
                    if chosen.is_empty() {
                        return Err("请选择资源".into());
                    }
                    let commands = self
                        .harvest
                        .borrow()
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| chosen.contains(index))
                        .map(|(_, link)| CoreCommand::CreateTask {
                            spec: TaskSpec {
                                url: link.url.clone(),
                                filename: link.filename.clone(),
                                resource_kind: match link.extension.as_str() {
                                    "m3u8" => ResourceKind::Hls,
                                    "mpd" => ResourceKind::Dash,
                                    _ => ResourceKind::File,
                                },
                                download_dir: self.window.get_output_dir().into(),
                                headers: std::collections::BTreeMap::from([(
                                    "Referer".into(),
                                    source.clone(),
                                )]),
                                ..Default::default()
                            },
                        })
                        .collect();
                    if (self.batch)(commands) {
                        self.window.set_status_tone("success".into());
                        self.window
                            .set_status("所选资源已提交，结果见任务列表".into());
                    } else {
                        self.window.set_status_tone("error".into());
                        self.window.set_status("命令队列已满，请稍后重试".into());
                    }
                } else {
                    let probe_urls = if action == "probe" {
                        let chosen = self.chosen();
                        if chosen.is_empty() {
                            return Err("请选择要探测大小的资源".into());
                        }
                        self.harvest
                            .borrow()
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| chosen.contains(index))
                            .map(|(_, link)| link.url.clone())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let referer = if action == "probe" {
                        source.clone()
                    } else {
                        String::new()
                    };
                    self.command(CoreCommand::HarvestPage {
                        url: source,
                        referer,
                        probe_urls,
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn crawl_spec(&self) -> Result<CrawlSpec, String> {
        let w = &self.window;
        let max_depth = w
            .get_max_depth()
            .parse::<u32>()
            .ok()
            .filter(|n| *n <= 10)
            .ok_or("最大深度应为 0 至 10")?;
        let max_pages = w
            .get_max_pages()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=500).contains(n))
            .ok_or("页面上限应为 1 至 500")?;
        let page_concurrency = w
            .get_concurrency()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=2).contains(n))
            .ok_or("页面并发应为 1 或 2")?;
        let sync_interval_secs = w
            .get_sync_interval()
            .parse::<u64>()
            .ok()
            .filter(|n| *n == 0 || *n >= 60)
            .ok_or("同步间隔应为 0 或至少 60 秒")?;
        let split = |text: slint::SharedString| {
            text.split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let queue_id = w.get_queue_id().trim().to_owned();
        Ok(CrawlSpec {
            entry_url: w.get_source().trim().into(),
            output_dir: w.get_output_dir().trim().into(),
            queue_id: if queue_id.is_empty() {
                hls_client::DEFAULT_QUEUE_ID.into()
            } else {
                queue_id
            },
            same_origin: w.get_same_origin(),
            offline: w.get_offline(),
            max_depth,
            max_pages,
            page_concurrency,
            sync_interval_secs,
            extensions: split(w.get_extensions()),
            include_paths: split(w.get_includes()),
            exclude_paths: split(w.get_excludes()),
        })
    }

    pub fn response(&self, response: &CorePipeResponse) {
        let id = response.request_id();
        if id.is_some() && self.refresh_pending.get() == id {
            self.refresh_pending.set(None);
            // A user command owns the next visible state. A background response
            // must not overwrite it or restore a project while creating another.
            if self.pending.get().is_none() && !self.window.get_creating() {
                if let CorePipeResponse::Crawl { projects, .. } = response {
                    let mut current = self.projects.borrow_mut();
                    for project in projects {
                        if let Some(item) = current.iter_mut().find(|item| item.id == project.id) {
                            *item = project.clone();
                        }
                    }
                    self.set_project_labels(&current);
                    drop(current);
                    self.render_project();
                }
            }
            return;
        }
        if self.pending.get() != id || id.is_none() {
            return;
        }
        self.pending.set(None);
        if let Some(message) = crate::core_feedback::response_error(response) {
            self.creating_project.set(false);
            self.listing_projects.set(false);
            self.window.set_busy(false);
            self.window.set_status_tone("error".into());
            self.window.set_status(message.into());
            return;
        }
        self.window.set_busy(false);
        match response {
            CorePipeResponse::ZipPreview { preview, .. } => {
                self.window.set_summary(
                    format!(
                        "{} 项{} · 读取元数据 {}",
                        preview.entries.len(),
                        if preview.zip64 { " · ZIP64" } else { "" },
                        crate::format_bytes(preview.metadata_bytes_read)
                    )
                    .into(),
                );
                self.rows.set_vec(
                    preview
                        .entries
                        .iter()
                        .enumerate()
                        .map(|(index, entry)| ResourceRow {
                            id: index.to_string().into(),
                            label: entry.path.clone().into(),
                            detail: format!(
                                "{} · 压缩后 {} · {}{}",
                                crate::format_bytes(entry.uncompressed_bytes),
                                crate::format_bytes(entry.compressed_bytes),
                                match entry.method {
                                    0 => "仅存储".to_string(),
                                    8 => "Deflate".to_string(),
                                    other => format!("压缩方法 {other}"),
                                },
                                if entry.encrypted { " · 加密" } else { "" }
                            )
                            .into(),
                            selected: false,
                        })
                        .collect::<Vec<_>>(),
                );
            }
            CorePipeResponse::Crawl { projects, .. } => {
                let selected = if self.creating_project.replace(false) {
                    projects.first().map(|p| p.id.clone())
                } else {
                    self.projects
                        .borrow()
                        .get(self.window.get_project_index().max(0) as usize)
                        .map(|p| p.id.clone())
                };
                let mut current = self.projects.borrow_mut();
                if self.listing_projects.replace(false) {
                    current.clear();
                }
                for project in projects {
                    if let Some(item) = current.iter_mut().find(|item| item.id == project.id) {
                        *item = project.clone();
                    } else {
                        current.push(project.clone());
                    }
                }
                self.set_project_labels(&current);
                let index = selected
                    .and_then(|id| current.iter().position(|p| p.id == id))
                    .unwrap_or(current.len().saturating_sub(1));
                self.window.set_project_index(index as i32);
                drop(current);
                self.render_project();
            }
            // Workbench applies these events once through event().
            CorePipeResponse::Events { .. } => {}
            _ => {}
        }
    }

    pub fn resynchronize(&self) {
        self.seen.borrow_mut().clear();
        self.pending.set(None);
        self.refresh_pending.set(None);
        self.creating_project.set(false);
        self.listing_projects.set(false);
        self.window.set_busy(false);
    }

    fn harvest_row_detail(link: &HarvestCandidate) -> slint::SharedString {
        format!(
            "{} · {} · {}",
            match link.category.as_str() {
                "video" => "视频",
                "audio" => "音频",
                "archive" => "压缩包",
                "document" => "文档",
                "program" => "程序",
                "playlist" => "播放列表",
                _ => "其他",
            },
            if link.size > 0 {
                crate::format_bytes(link.size)
            } else {
                "大小未知".into()
            },
            link.extension
        )
        .into()
    }

    pub fn event(&self, envelope: &EventEnvelope) {
        if envelope.sequence > 0 {
            let mut seen = self.seen.borrow_mut();
            if seen.contains(&envelope.sequence) {
                return;
            }
            seen.push_back(envelope.sequence);
            if seen.len() > 512 {
                seen.pop_front();
            }
        }
        match &envelope.event {
            CoreEvent::HarvestResult { url, links }
                if self.window.get_mode() == "harvest"
                    && self.window.get_source().trim() == url =>
            {
                *self.harvest.borrow_mut() = links.clone();
                self.window.set_busy(false);
                self.rows.set_vec(
                    links
                        .iter()
                        .enumerate()
                        .map(|(index, link)| ResourceRow {
                            id: index.to_string().into(),
                            label: if link.filename.is_empty() {
                                crate::safe_display_url(&link.url)
                            } else {
                                link.filename.clone()
                            }
                            .into(),
                            detail: Self::harvest_row_detail(link),
                            selected: false,
                        })
                        .collect::<Vec<_>>(),
                );
            }
            CoreEvent::HarvestProbeResult { url, links }
                if self.window.get_mode() == "harvest"
                    && self.window.get_source().trim() == url =>
            {
                self.window.set_busy(false);
                let probed: std::collections::HashMap<&str, u64> = links
                    .iter()
                    .map(|item| (item.url.as_str(), item.size))
                    .collect();
                let mut current = self.harvest.borrow_mut();
                for (index, item) in current.iter_mut().enumerate() {
                    if let Some(&size) = probed.get(item.url.as_str()) {
                        if size > 0 {
                            item.size = size;
                        }
                        if let Some(mut row) = self.rows.row_data(index) {
                            row.detail = Self::harvest_row_detail(item);
                            self.rows.set_row_data(index, row);
                        }
                    }
                }
                self.window.set_status_tone("success".into());
                self.window
                    .set_status(format!("已探测 {} 项资源大小", links.len()).into());
            }
            _ => {}
        }
    }

    fn set_project_labels(&self, projects: &[CrawlProject]) {
        self.window.set_projects(ModelRc::new(VecModel::from(
            projects
                .iter()
                .map(|p| {
                    format!(
                        "{} · {}",
                        crate::safe_display_url(&p.spec.entry_url),
                        crawl_status(&p.status)
                    )
                    .into()
                })
                .collect::<Vec<_>>(),
        )));
    }

    fn render_project(&self) {
        let projects = self.projects.borrow();
        let Some(project) = projects.get(self.window.get_project_index().max(0) as usize) else {
            self.window.set_creating(true);
            self.rows.set_vec(Vec::new());
            self.window.set_summary("尚无项目，可创建抓站项目".into());
            return;
        };
        let selected: HashSet<_> = if *self.rendered_project_id.borrow() == project.id {
            self.rows
                .iter()
                .filter(|r| r.selected)
                .map(|r| r.id.to_string())
                .collect()
        } else {
            HashSet::new()
        };
        *self.rendered_project_id.borrow_mut() = project.id.clone();
        self.window.set_creating(false);
        self.window.set_summary(
            format!(
                "{} · 已访问 {} 页 · {} 个资源{}",
                crawl_status(&project.status),
                project.visited_pages,
                project.resources.len(),
                if project.reason.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", project.reason)
                }
            )
            .into(),
        );
        let rows: Vec<_> = project
            .resources
            .iter()
            .map(|r| ResourceRow {
                id: r.url.clone().into(),
                label: crate::safe_display_url(&r.url).into(),
                detail: format!(
                    "{} · {} {}",
                    match r.kind.as_str() {
                        "page" => "网页",
                        "style" => "样式表",
                        "file" => "文件",
                        other => other,
                    },
                    if r.saved {
                        "已保存"
                    } else if r.selected {
                        "已确认下载"
                    } else {
                        "待确认"
                    },
                    r.error
                )
                .into(),
                selected: selected.contains(&r.url),
            })
            .collect();
        if self.rows.row_count() == rows.len()
            && self
                .rows
                .iter()
                .zip(&rows)
                .all(|(old, new)| old.id == new.id)
        {
            for (index, row) in rows.into_iter().enumerate() {
                if self.rows.row_data(index).as_ref() != Some(&row) {
                    self.rows.set_row_data(index, row);
                }
            }
        } else {
            self.rows.set_vec(rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(mode: &str) -> Rc<ResourceTools> {
        crate::offscreen::OffscreenPlatform::init_test();
        ResourceTools::new(
            mode,
            "",
            &WorkbenchWindow::new().unwrap(),
            Rc::new(|_| true),
            Rc::new(|_| true),
            Rc::new(|| 1),
        )
        .unwrap()
    }

    fn resource_event(sequence: u64, name: &str) -> EventEnvelope {
        EventEnvelope {
            sequence,
            event: CoreEvent::HarvestResult {
                url: String::new(),
                links: vec![HarvestCandidate {
                    url: format!("https://cdn.test/{name}"),
                    filename: name.into(),
                    extension: "bin".into(),
                    category: "other".into(),
                    size: 10,
                }],
            },
        }
    }

    #[test]
    fn duplicate_harvest_event_preserves_checked_rows() {
        let tools = tools("harvest");
        tools.window.set_source("https://example.test/".into());
        let event = EventEnvelope {
            sequence: 50,
            event: CoreEvent::HarvestResult {
                url: "https://example.test/".into(),
                links: vec![HarvestCandidate {
                    filename: "first".into(),
                    ..Default::default()
                }],
            },
        };
        tools.event(&event);
        tools.window.invoke_toggle("0".into(), true);
        tools.event(&event);
        assert!(tools.rows.row_data(0).unwrap().selected);
        tools.event(&EventEnvelope {
            sequence: 51,
            event: event.event.clone(),
        });
        assert!(!tools.rows.row_data(0).unwrap().selected);
        tools.resynchronize();
        tools.event(&EventEnvelope {
            sequence: 1,
            event: event.event,
        });
        assert_eq!(tools.rows.row_count(), 1);
    }

    #[test]
    fn harvest_probe_requires_selection_forwards_referer_and_patches_in_place() {
        crate::offscreen::OffscreenPlatform::init_test();
        let sent = Rc::new(RefCell::new(Vec::<CorePipeRequest>::new()));
        let sent_capture = Rc::clone(&sent);
        let tools = ResourceTools::new(
            "harvest",
            "",
            &WorkbenchWindow::new().unwrap(),
            Rc::new(move |req| {
                sent_capture.borrow_mut().push(req);
                true
            }),
            Rc::new(|_| true),
            Rc::new(|| 99),
        )
        .unwrap();
        tools
            .window
            .set_source("https://example.test/gallery".into());
        tools.event(&EventEnvelope {
            sequence: 10,
            event: CoreEvent::HarvestResult {
                url: "https://example.test/gallery".into(),
                links: vec![
                    HarvestCandidate {
                        url: "https://cdn.example.test/a.mp4".into(),
                        filename: "alpha.mp4".into(),
                        extension: "mp4".into(),
                        category: "media".into(),
                        size: 0,
                    },
                    HarvestCandidate {
                        url: "https://cdn.example.test/b.zip".into(),
                        filename: "beta.zip".into(),
                        extension: "zip".into(),
                        category: "archive".into(),
                        size: 0,
                    },
                ],
            },
        });
        sent.borrow_mut().clear();

        // Empty selection must NOT trigger a full-page re-harvest.
        tools.window.invoke_action("probe".into());
        assert!(sent.borrow().is_empty());
        assert!(tools.window.get_status().contains("请选择要探测"));

        // Selecting row 1 sends probe_urls for row 1 only with Referer == source.
        tools.window.invoke_toggle("1".into(), true);
        tools.window.invoke_action("probe".into());
        assert_eq!(sent.borrow().len(), 1);
        match &sent.borrow()[0] {
            CorePipeRequest::Command {
                command:
                    CoreCommand::HarvestPage {
                        url,
                        referer,
                        probe_urls,
                    },
                ..
            } => {
                assert_eq!(url, "https://example.test/gallery");
                assert_eq!(referer, "https://example.test/gallery");
                assert_eq!(
                    probe_urls,
                    &vec!["https://cdn.example.test/b.zip".to_string()]
                );
            }
            other => panic!("unexpected request: {other:?}"),
        }

        // HarvestProbeResult patches row 1's size in place without dropping row 0, labels, or selection.
        tools.event(&EventEnvelope {
            sequence: 11,
            event: CoreEvent::HarvestProbeResult {
                url: "https://example.test/gallery".into(),
                links: vec![HarvestCandidate {
                    url: "https://cdn.example.test/b.zip".into(),
                    size: 2048,
                    ..Default::default()
                }],
            },
        });
        assert_eq!(tools.rows.row_count(), 2);
        let row0 = tools.rows.row_data(0).unwrap();
        let row1 = tools.rows.row_data(1).unwrap();
        assert_eq!(row0.label.as_str(), "alpha.mp4");
        assert!(!row0.selected);
        assert!(row0.detail.contains("大小未知"));
        assert_eq!(row1.label.as_str(), "beta.zip");
        assert!(row1.selected);
        assert!(row1.detail.contains("压缩包") && row1.detail.contains("zip"));
        assert!(!row1.detail.contains("大小未知"));
    }

    #[test]
    fn resource_sequence_history_is_bounded_and_zero_is_not_deduplicated() {
        let tools = tools("harvest");
        for sequence in 1..=513 {
            tools.event(&resource_event(sequence, "file"));
        }
        assert_eq!(tools.seen.borrow().len(), 512);
        assert_eq!(tools.seen.borrow().front(), Some(&2));
        tools.event(&resource_event(0, "zero"));
        tools.event(&resource_event(0, "zero again"));
        assert_eq!(tools.rows.row_data(0).unwrap().label, "zero again");
    }

    #[test]
    fn crawl_queue_combo_maps_profile_names_to_queue_ids() {
        let tools = tools("crawl");
        tools.set_queues(&[
            hls_client::QueueProfile::default(),
            hls_client::QueueProfile {
                id: "crawl-night".into(),
                name: "夜间抓站队列".into(),
                priority: 5,
                ..Default::default()
            },
        ]);
        assert_eq!(
            tools
                .window
                .get_queue_names()
                .iter()
                .map(String::from)
                .collect::<Vec<_>>(),
            vec!["默认队列", "夜间抓站队列"]
        );
        assert_eq!(tools.window.get_queue_id().as_str(), "default");
        tools.window.invoke_queue_selected(1);
        assert_eq!(tools.window.get_queue_id().as_str(), "crawl-night");
        tools.window.set_source("https://example.test/".into());
        assert_eq!(tools.crawl_spec().unwrap().queue_id, "crawl-night");
    }
}
