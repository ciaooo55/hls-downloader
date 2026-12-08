/// 任务状态的唯一定义。线上仍是 snake_case 字符串（TaskSnapshot.status），
/// 所有“是否在跑 / 是否在本地处理 / 中文标签”的判断都走这里，Core 与界面不再各写一份列表。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    Queued,
    Parsing,
    Downloading,
    Recording,
    Merging,
    Remuxing,
    Processing,
    Finalizing,
    Checking,
    Paused,
    Completed,
    Failed,
    Canceled,
}

impl TaskStatus {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => Self::Queued,
            "parsing" => Self::Parsing,
            "downloading" => Self::Downloading,
            "recording" => Self::Recording,
            "merging" => Self::Merging,
            "remuxing" => Self::Remuxing,
            "processing" => Self::Processing,
            "finalizing" => Self::Finalizing,
            "checking" => Self::Checking,
            "paused" => Self::Paused,
            "completed" | "done" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "canceled" | "cancelled" => Self::Canceled,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Parsing => "parsing",
            Self::Downloading => "downloading",
            Self::Recording => "recording",
            Self::Merging => "merging",
            Self::Remuxing => "remuxing",
            Self::Processing => "processing",
            Self::Finalizing => "finalizing",
            Self::Checking => "checking",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "排队中",
            Self::Parsing => "解析中",
            Self::Downloading => "下载中",
            Self::Recording => "录制中",
            Self::Merging => "合并中",
            Self::Remuxing => "封装中",
            Self::Processing => "处理中",
            Self::Finalizing => "收尾中",
            Self::Checking => "校验中",
            Self::Paused => "已暂停",
            Self::Completed => "已完成",
            Self::Failed => "失败",
            Self::Canceled => "已取消",
        }
    }

    /// 正在从网络收数据。
    pub fn is_transferring(self) -> bool {
        matches!(self, Self::Downloading | Self::Recording)
    }

    /// 数据已到本地，正在合并、封装、校验等。
    pub fn is_processing(self) -> bool {
        matches!(
            self,
            Self::Merging | Self::Remuxing | Self::Processing | Self::Finalizing | Self::Checking
        )
    }

    /// 有工作线程在处理它（含解析阶段）。
    pub fn is_running(self) -> bool {
        self == Self::Parsing || self.is_transferring() || self.is_processing()
    }

    /// 占着队列名额：排队中或正在处理。
    pub fn is_live(self) -> bool {
        self == Self::Queued || self.is_running()
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

/// 字符串状态的便捷判断；未知状态一律为 false。
pub fn status_is(value: &str, test: fn(TaskStatus) -> bool) -> bool {
    TaskStatus::parse(value).is_some_and(test)
}

impl crate::TaskSnapshot {
    /// Returns the task's status classification, or `None` for an unknown wire value.
    pub fn status_kind(&self) -> Option<TaskStatus> {
        TaskStatus::parse(&self.status)
    }
}
