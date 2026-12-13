//! model.json 的存储层：原子读写 + 进程内缓存 + 版本号 + 24h 幂等表。
//!
//! # 为什么单独一层
//!
//! 通道模型（[`super::Model`]）是 WebUI 新契约的唯一真相，写接口要同时满足三件事：
//! 乐观锁（`expected_version`）、`request_id` 幂等（重复提交返回首次结果）、失败不落盘。
//! 三者都需要“同一份当前模型 + 同一张幂等表”，所以集中到 [`ModelStore`]，handler 只调方法。
//!
//! # 备选与被否掉的做法
//!
//! - **每次请求直接读文件**：写路径会拿到两份不同的“当前版本”，乐观锁形同虚设；读路径也
//!   无法区分“文件不存在”和“文件读坏了”。→ 否。
//! - **把幂等表也写进 model.json**：幂等响应体里有整份 routing 视图，文件会随写次数膨胀，
//!   且幂等只需 24h 生命周期，重启后重建更简单。→ 否，幂等表只放内存。
//! - **用 `std::sync::RwLock` 让读并发**：当前写路径要“先校验再落盘”，读到的必须是同一份
//!   快照，且控制面 QPS 极低；`Mutex` 更不容易写出撕裂的中间状态。→ 选 `Mutex`。
//!
//! # 边界（什么情况下不成立）
//!
//! - 幂等表是**进程内**的：daemon 重启后同一 `request_id` 会重新执行一次。契约只要求
//!   “重复提交返回首次结果”，不承诺跨重启；真要跨重启得把响应体落盘，收益不抵复杂度。
//! - 缓存只随本模块的写路径更新：外部直接改 model.json 需要显式 [`ModelStore::reload`]
//!   （只有测试与运维脚本会这么做）。
//! - 读不到/读不懂文件时读路径降级（空模型 + 原因），写路径 fail-closed（拒绝覆盖）。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Model, IDEMPOTENCY_TTL_SECS, MODEL_SCHEMA};

/// 模型文件名（状态目录下，默认 `/var/lib/khaen/model.json`）。
pub const MODEL_FILE: &str = "model.json";
/// model.json 的大小上限（1 MiB；22 lane 的模型远小于这个数）。
pub const MAX_MODEL_BYTES: u64 = 1024 * 1024;
/// 幂等表最多保留的 `request_id` 条数（超出按到达顺序淘汰最早的）。
pub const MAX_IDEMPOTENCY_ENTRIES: usize = 512;

/// 存储层错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// 读/写文件失败（权限、磁盘、目录不可建）。
    Io(String),
    /// 文件存在但不是合法模型（JSON 坏了、schema 不符）：写路径 fail-closed。
    Decode(String),
    /// 文件超过 [`MAX_MODEL_BYTES`]。
    TooLarge(u64),
}

impl StoreError {
    /// 稳定错误码（错误 envelope 用）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "internal_error",
            Self::Decode(_) => "model_corrupt",
            Self::TooLarge(_) => "model_too_large",
        }
    }

    /// 人读原因（GET 的 `reasons` 与写路径的 `message` 共用）。
    pub fn message(&self) -> String {
        match self {
            Self::Io(reason) => format!("cannot access model.json: {reason}"),
            Self::Decode(reason) => {
                format!("model.json is not a usable {MODEL_SCHEMA} file: {reason}")
            }
            Self::TooLarge(size) => {
                format!("model.json is {size} bytes, exceeding the {MAX_MODEL_BYTES}-byte limit")
            }
        }
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for StoreError {}

/// 一次读取的结果：模型 + 磁盘状态 + 读盘失败原因。
///
/// 读路径**不因文件缺失/损坏而失败**：没有 model 文件就是“空路由表”（`cells: []`，
/// 不是错误），损坏时把原因原样带出，由 handler 写进 `reasons`。
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// 当前模型（保证 `schema` 与输出通道规范；`cells` 可能为空）。
    pub model: Model,
    /// model.json 是否存在。
    pub exists: bool,
    /// 读盘/解析失败的原因（成功或文件不存在时为 `None`）。
    pub error: Option<StoreError>,
}

impl Snapshot {
    /// 当前配置版本（没有模型文件时为 0）。
    pub fn version(&self) -> u64 {
        self.model.version
    }
}

/// 幂等表里的一条首次响应。
#[derive(Debug, Clone)]
struct Idempotent {
    /// 首次成功的响应体（原样保存；重放时补 `duplicate: true`）。
    response: Value,
    /// 记录时刻（TTL 用；进程内单调时钟）。
    recorded_at: Instant,
}

/// 进程内状态（懒加载 + 幂等表）。
#[derive(Debug)]
struct Inner {
    /// 是否已经从磁盘读过（`false` 时 `model` 只是占位空模型）。
    loaded: bool,
    /// 缓存的当前模型。
    model: Model,
    /// 最近一次读盘的结果：文件是否存在。
    exists: bool,
    /// 最近一次读盘的失败原因。
    error: Option<StoreError>,
    /// `request_id` -> 首次响应。
    idempotency: BTreeMap<String, Idempotent>,
    /// `request_id` 到达顺序（FIFO 淘汰）。
    idempotency_order: VecDeque<String>,
    /// 在途的模型写事务数（编译 -> prepare -> 落盘 -> commit；见 [`ModelStore::begin_write`]）。
    writes_in_flight: usize,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            loaded: false,
            model: Model::empty(0),
            exists: false,
            error: None,
            idempotency: BTreeMap::new(),
            idempotency_order: VecDeque::new(),
            writes_in_flight: 0,
        }
    }
}

/// 通道模型存储（Clone 只是共享同一份进程内状态）。
#[derive(Debug, Clone)]
pub struct ModelStore {
    inner: Arc<Mutex<Inner>>,
    dir: PathBuf,
}

impl ModelStore {
    /// 用状态目录新建（`<state_dir>/model.json`；生产 `state_dir` 默认 `/var/lib/khaen`）。
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            dir: state_dir.as_ref().to_path_buf(),
        }
    }
}

impl ModelStore {
    /// model.json 的完整路径。
    pub fn path(&self) -> PathBuf {
        self.dir.join(MODEL_FILE)
    }

    /// 标记一次模型写事务开始（编译 -> prepare -> 落盘 -> commit），返回 Drop 自减的守卫。
    ///
    /// 启动下发（`crate::startup_apply`）用它判断“用户编辑是否正在进行中”：有写事务在途时
    /// 启动下发跳过，避免把自己（启动瞬间读到的）候选模型盖到用户刚提交的编辑上。
    /// 写路径本身的行为不变：计数只观察，不串行化。
    pub fn begin_write(&self) -> ModelWriteInFlight {
        self.lock().writes_in_flight += 1;
        ModelWriteInFlight {
            store: self.clone(),
        }
    }

    /// 当前在途的模型写事务数（启动下发与测试用）。
    pub fn writes_in_flight(&self) -> usize {
        self.lock().writes_in_flight
    }

    /// 取锁（poison 视为可恢复：存储层没有会 panic 的临界区）。
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 首次访问时读盘（失败只记录原因，不 panic、不返回 Err）。
    fn ensure_loaded(&self, inner: &mut Inner) {
        if inner.loaded {
            return;
        }
        let (model, exists, error) = read_from_disk(&self.dir);
        inner.model = model;
        inner.exists = exists;
        inner.error = error;
        inner.loaded = true;
    }

    /// 当前快照（读路径；文件缺失/损坏也返回 Ok + 原因）。
    pub fn snapshot(&self) -> Snapshot {
        let mut inner = self.lock();
        self.ensure_loaded(&mut inner);
        Snapshot {
            model: inner.model.clone(),
            exists: inner.exists,
            error: inner.error.clone(),
        }
    }

    /// 当前模型的克隆（不含诊断信息；等价 `snapshot().model`）。
    pub fn model(&self) -> Model {
        self.snapshot().model
    }

    /// 当前配置版本（没有模型文件时为 0）。
    pub fn version(&self) -> u64 {
        self.snapshot().version()
    }

    /// 强制重读磁盘（外部改了 model.json 时用；测试也用它验证落盘结果）。
    pub fn reload(&self) -> Snapshot {
        {
            let mut inner = self.lock();
            inner.loaded = false;
        }
        self.snapshot()
    }

    /// 已持久化的软件总音量（dB；`None` = 从未设置 → 0 dB）。
    pub fn master_volume_db(&self) -> Option<f32> {
        let mut inner = self.lock();
        self.ensure_loaded(&mut inner);
        inner.model.master_volume_db
    }

    /// 持久化软件总音量（D-030）：单次持锁读改写，不会覆盖并发写路径的其它 model 字段。
    ///
    /// 不改 `version`（总音量不是方案内容，改它不该触发重编/重下发）；`model.json` 还不存在时
    /// 返回 `Ok(None)`（**不**为了一个音量值凭空造一份模型文件，种子/写路由路径拥有它）。
    pub fn set_master_volume_db(&self, db: f32) -> Result<Option<f32>, StoreError> {
        let mut inner = self.lock();
        self.ensure_loaded(&mut inner);
        if !inner.exists {
            return Ok(None);
        }
        let mut model = inner.model.clone();
        model.master_volume_db = Some(db);
        let stored = self.write_locked(&mut inner, model)?;
        Ok(stored.master_volume_db)
    }

    /// 用户期望的静音开关（T42；None = 从没表过态）。
    ///
    /// 只读 daemon 侧的用户意图，**不**是引擎的静音回读（那是 rt-host status 的 mute 字段）；
    /// 引擎因保护/设备缺失自动静音不会写这里（两种语义分开，见 crate::mute_restore）。
    pub fn desired_mute(&self) -> Option<bool> {
        let mut inner = self.lock();
        self.ensure_loaded(&mut inner);
        inner.model.desired_mute
    }

    /// 持久化用户静音意图（T42）：单次持锁读改写，不覆盖并发写路径的其它 model 字段。
    ///
    /// 不改 version（静音开关不是方案内容，改它不该触发重编/重下发）；model.json 还不存在时
    /// 返回 Ok(None)（不为了一个开关凭空造一份模型文件，种子/写路径拥有它）。
    pub fn set_desired_mute(&self, mute: bool) -> Result<Option<bool>, StoreError> {
        let mut inner = self.lock();
        self.ensure_loaded(&mut inner);
        if !inner.exists {
            return Ok(None);
        }
        let mut model = inner.model.clone();
        model.desired_mute = Some(mute);
        let stored = self.write_locked(&mut inner, model)?;
        Ok(stored.desired_mute)
    }

    /// 落盘并更新缓存：规范形态 -> 写唯一 tmp -> rename -> 更新内存。
    ///
    /// 调用方负责先完成校验与乐观锁；本方法只做“写下去”这一件事。任何 IO 失败都**不改**
    /// 内存缓存（磁盘与缓存不会分叉）。
    pub fn save(&self, model: Model) -> Result<Model, StoreError> {
        let mut inner = self.lock();
        self.write_locked(&mut inner, model)
    }

    /// 版本 +1 并落盘（commit 成功的块边界调用；返回新版本）。
    pub fn bump_version(&self, updated_at: Option<&str>) -> Result<u64, StoreError> {
        let mut inner = self.lock();
        self.ensure_loaded(&mut inner);
        let mut model = inner.model.clone();
        model.version = model.version.saturating_add(1);
        if let Some(at) = updated_at {
            model.updated_at = Some(at.to_string());
        }
        let stored = self.write_locked(&mut inner, model)?;
        Ok(stored.version)
    }

    /// 已经持锁时的写盘 + 缓存更新。
    fn write_locked(&self, inner: &mut Inner, mut model: Model) -> Result<Model, StoreError> {
        model.schema = MODEL_SCHEMA.to_string();
        model.normalize();
        let bytes = serde_json::to_vec_pretty(&model)
            .map_err(|error| StoreError::Io(format!("cannot encode the model: {error}")))?;
        let size = bytes.len() as u64;
        if size > MAX_MODEL_BYTES {
            return Err(StoreError::TooLarge(size));
        }
        let path = self.path();
        crate::plan_store::write_atomic(&self.dir, &path, &bytes).map_err(StoreError::Io)?;
        inner.model = model.clone();
        inner.exists = true;
        inner.error = None;
        inner.loaded = true;
        Ok(model)
    }

    /// 记下某个 `request_id` 的首次成功响应（重复提交时由 [`Self::replay`] 原样返回）。
    pub fn remember(&self, request_id: &str, response: Value) {
        let mut inner = self.lock();
        let now = Instant::now();
        prune_idempotency(&mut inner, now);
        let fresh = inner
            .idempotency
            .insert(
                request_id.to_string(),
                Idempotent {
                    response,
                    recorded_at: now,
                },
            )
            .is_none();
        if fresh {
            inner.idempotency_order.push_back(request_id.to_string());
        }
        while inner.idempotency_order.len() > MAX_IDEMPOTENCY_ENTRIES {
            if let Some(oldest) = inner.idempotency_order.pop_front() {
                inner.idempotency.remove(&oldest);
            }
        }
    }

    /// 命中幂等表时返回首次响应（已补 `duplicate: true`）；未命中返回 `None`。
    pub fn replay(&self, request_id: &str) -> Option<Value> {
        let mut inner = self.lock();
        prune_idempotency(&mut inner, Instant::now());
        let entry = inner.idempotency.get(request_id)?;
        let mut body = entry.response.clone();
        if let Value::Object(map) = &mut body {
            map.insert("duplicate".to_string(), Value::Bool(true));
        }
        Some(body)
    }

    /// 幂等表当前条数（测试/诊断用）。
    pub fn idempotency_len(&self) -> usize {
        self.lock().idempotency.len()
    }

    /// 清空幂等表（测试用）。
    pub fn clear_idempotency(&self) {
        let mut inner = self.lock();
        inner.idempotency.clear();
        inner.idempotency_order.clear();
    }
}

/// 一次模型写事务的在途标记（Drop 时自减；panic 展开也会释放，不会永久卡住启动路径）。
#[derive(Debug)]
pub struct ModelWriteInFlight {
    store: ModelStore,
}

impl Drop for ModelWriteInFlight {
    fn drop(&mut self) {
        let mut inner = self.store.lock();
        inner.writes_in_flight = inner.writes_in_flight.saturating_sub(1);
    }
}

/// 清掉超过 TTL 的幂等条目，并修剪顺序表。
fn prune_idempotency(inner: &mut Inner, now: Instant) {
    if inner.idempotency.is_empty() {
        return;
    }
    let ttl = Duration::from_secs(IDEMPOTENCY_TTL_SECS);
    let expired: Vec<String> = inner
        .idempotency
        .iter()
        .filter(|(_, entry)| now.saturating_duration_since(entry.recorded_at) >= ttl)
        .map(|(key, _)| key.clone())
        .collect();
    if expired.is_empty() {
        return;
    }
    for key in expired {
        inner.idempotency.remove(&key);
    }
    let live: BTreeSet<String> = inner.idempotency.keys().cloned().collect();
    inner.idempotency_order.retain(|key| live.contains(key));
}

/// 从磁盘读模型：不存在 -> 空模型；超限/损坏 -> 空模型 + 原因。
fn read_from_disk(dir: &Path) -> (Model, bool, Option<StoreError>) {
    let path = dir.join(MODEL_FILE);
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Model::empty(0), false, None);
        }
        Err(error) => {
            return (
                Model::empty(0),
                true,
                Some(StoreError::Io(format!(
                    "cannot stat {}: {error}",
                    path.display()
                ))),
            );
        }
    };
    if metadata.len() > MAX_MODEL_BYTES {
        return (
            Model::empty(0),
            true,
            Some(StoreError::TooLarge(metadata.len())),
        );
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                Model::empty(0),
                true,
                Some(StoreError::Io(format!(
                    "cannot read {}: {error}",
                    path.display()
                ))),
            );
        }
    };
    match decode(&bytes) {
        Ok(model) => (model, true, None),
        Err(error) => (Model::empty(0), true, Some(error)),
    }
}

/// 解码并校验 schema（schema 缺失或不符一律 fail-closed）。
///
/// 公开是为了让离线工具（examples/plan-dump）用**同一条**校验路径读 model.json，
/// 而不是各自 from_slice 出一份“能读但不可信”的模型。
pub fn decode(bytes: &[u8]) -> Result<Model, StoreError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| StoreError::Decode(format!("invalid JSON: {error}")))?;
    let schema = value.get("schema").and_then(Value::as_str);
    if schema != Some(MODEL_SCHEMA) {
        return Err(StoreError::Decode(format!(
            "schema is {schema:?}, expected {MODEL_SCHEMA:?}"
        )));
    }
    serde_json::from_value(value)
        .map_err(|error| StoreError::Decode(format!("does not match {MODEL_SCHEMA}: {error}")))
}
