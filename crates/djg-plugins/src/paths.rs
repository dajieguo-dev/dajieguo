use std::path::PathBuf;

/// 应用数据目录布局。默认 `~/.dajieguo`，可用 `DAJIEGUO_HOME` 覆盖。
#[derive(Clone, Debug)]
pub struct AppPaths {
    pub home: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Self {
        let home = std::env::var_os("DAJIEGUO_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| dirs::home_dir().map(|h| h.join(".dajieguo")))
            .unwrap_or_else(|| PathBuf::from(".dajieguo"));
        Self { home }
    }

    pub fn at(home: PathBuf) -> Self {
        Self { home }
    }

    /// 旧版单文件配置路径：未迁移时作为活跃配置读取，迁移后不再读写（仅改名备份用）。
    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    /// 新版分片配置目录（`<数据目录>/config`）。
    pub fn config_dir(&self) -> PathBuf {
        self.home.join("config")
    }

    /// 分片迁移提交标记文件（存在即表示配置已拆到 `config/` 目录）。
    pub fn config_version_file(&self) -> PathBuf {
        self.config_dir().join(".version")
    }

    /// 指定分片文件的完整路径（参数是分片文件名，如 `models.toml`）。
    pub fn config_shard_file(&self, file_name: &str) -> PathBuf {
        self.config_dir().join(file_name)
    }

    /// 所有分片共用的跨进程写锁/迁移锁（与旧版 `config.toml` 的锁文件同名）。
    pub fn config_lock_file(&self) -> PathBuf {
        self.home.join("config.lock")
    }

    pub fn credentials_file(&self) -> PathBuf {
        self.home.join("credentials.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
    }

    pub fn global_instructions(&self) -> PathBuf {
        self.home.join("AGENTS.md")
    }

    /// 日志目录。
    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("logs")
    }

    /// 网络访问监控记录所在目录。
    pub fn network_dir(&self) -> PathBuf {
        self.home.join("network")
    }

    /// 网络访问监控记录文件（JSONL，仅本机保存，默认不启用）。
    pub fn network_log_file(&self) -> PathBuf {
        self.network_dir().join("requests.jsonl")
    }

    /// 运行操作审计记录所在目录。
    pub fn audit_dir(&self) -> PathBuf {
        self.home.join("audit")
    }

    /// 运行操作审计记录文件（JSONL，仅本机保存，默认不启用）。
    pub fn audit_log_file(&self) -> PathBuf {
        self.audit_dir().join("events.jsonl")
    }

    /// 本地模型 API 网关数据目录（脱敏审计明细与永久数值统计）。
    pub fn gateway_dir(&self) -> PathBuf {
        self.home.join("gateway")
    }

    /// 网关脱敏审计明细文件（JSONL，定期清理并压缩为数值统计）。
    pub fn gateway_audit_file(&self) -> PathBuf {
        self.gateway_dir().join("audit.jsonl")
    }

    /// 网关数值统计汇总文件（JSON，可选永久留存，不含正文或密钥）。
    pub fn gateway_rollup_file(&self) -> PathBuf {
        self.gateway_dir().join("usage-rollups.json")
    }

    /// 电脑操作辅助进程的工作目录：socket、令牌、日志。
    pub fn computer_dir(&self) -> PathBuf {
        self.home.join("computer")
    }

    /// 内置浏览器的数据目录：Cookie、localStorage 与缓存（重启后保留登录态）。
    pub fn browser_dir(&self) -> PathBuf {
        self.home.join("browser")
    }

    /// 全局任务（没选项目的对话）默认用的工作文件夹。
    pub fn default_workspace(&self) -> PathBuf {
        self.home.join("workspace")
    }

    /// 工作台状态库所在目录：项目身份、运行记录、请求账本。
    pub fn workbench_dir(&self) -> PathBuf {
        self.home.join("workbench")
    }

    pub fn workbench_db(&self) -> PathBuf {
        self.workbench_dir().join("state.sqlite3")
    }

    /// 本地可丢弃缓存目录（统计缓存等，损坏或删除后自动重建）。
    pub fn cache_dir(&self) -> PathBuf {
        self.home.join("cache")
    }

    /// 会话永久保留（永不自动清理）标记文件。
    pub fn storage_keep_file(&self) -> PathBuf {
        self.home.join("storage-keep.json")
    }

    /// 会话被手动删除但用户选择保留恢复文件时，`recovered-*` 的统一存放目录。
    pub fn preserved_recovered_dir(&self) -> PathBuf {
        self.home.join("recovered")
    }

    /// 独立工作目录（Git Worktree）都建在这里：`<仓库名>-<仓库标识>/<时间戳>-<随机后缀>`。
    pub fn worktrees_dir(&self) -> PathBuf {
        self.home.join("worktrees")
    }

    /// MCP 本机程序的工作目录：每个服务一个子目录，它们在里面运行。
    pub fn mcp_dir(&self) -> PathBuf {
        self.home.join("mcp")
    }

    /// 定时任务清单。
    pub fn schedules_file(&self) -> PathBuf {
        self.home.join("schedules.json")
    }

    /// 用户自己的工作流模板。
    pub fn templates_file(&self) -> PathBuf {
        self.home.join("workflow_templates.json")
    }

    /// 本地缓存：请求时报错「不支持图片输入」的模型列表。
    pub fn image_support_cache_file(&self) -> PathBuf {
        self.home.join("no-image-models.json")
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.home)?;
        builder.create(self.sessions_dir())?;
        builder.create(self.skills_dir())?;
        builder.create(self.logs_dir())?;
        Ok(())
    }
}
