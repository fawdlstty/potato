//! Prometheus / OpenMetrics 文本格式指标模块（feature = "metrics"）。
//!
//! 零外部依赖实现：counter / gauge / histogram 注册表 + Prometheus 文本
//! 格式（text/plain; version=0.0.4）渲染，供 `PipeContext::use_metrics`
//! 挂载 `/metrics` 端点或用户自渲染。
//!
//! 语义约定：
//! - 同名指标多次注册视为同一 family（help / kind 首次注册生效）；
//! - 同 name + 同 label 组合返回同一 series 句柄（key = 排序后的 label 对）；
//! - 数值统一用 [`AtomicF64`]（AtomicU64 位模式）无锁存取，无精度灾难；
//! - histogram 每 series 一把 `Mutex<HistogramState>`（桶边界 + 累积
//!   counts + sum + count），counts 为累积语义（counts[i] 含更低桶）；
//! - `buckets` 传空切片时回落默认桶 [`DEFAULT_BUCKETS`]；
//! - 类型冲突（同名先注册 histogram 再注册 counter 等）时返回游离句柄，
//!   不污染既有 family、不 panic。

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// 默认直方图桶边界（`histogram` 的 buckets 传空切片时使用）。
const DEFAULT_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// 原子 f64：`AtomicU64` 承载位模式，CAS 循环实现无锁 `fetch_add`。
#[derive(Default)]
struct AtomicF64 {
    bits: AtomicU64,
}

impl AtomicF64 {
    fn new(v: f64) -> Self {
        Self {
            bits: AtomicU64::new(v.to_bits()),
        }
    }

    fn load(&self) -> f64 {
        f64::from_bits(self.bits.load(Ordering::Relaxed))
    }

    fn store(&self, v: f64) {
        self.bits.store(v.to_bits(), Ordering::Relaxed);
    }

    /// 原子加 v，返回加后的值。
    fn fetch_add(&self, v: f64) -> f64 {
        let mut prev = self.bits.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(prev) + v).to_bits();
            match self
                .bits
                .compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return f64::from_bits(next),
                Err(cur) => prev = cur,
            }
        }
    }
}

impl fmt::Debug for AtomicF64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AtomicF64({})", self.load())
    }
}

/// series 标签对：label 按名排序后作为同 series 判定的 key 与渲染顺序。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LabelPair(Vec<(String, String)>);

impl LabelPair {
    fn new(labels: &[(&str, &str)]) -> Self {
        let mut inner: Vec<(String, String)> = labels
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        inner.sort();
        Self(inner)
    }

    /// 渲染为 `{k="v",...}`；无标签返回空串。
    fn render(&self) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        let mut out = String::from("{");
        for (i, (k, v)) in self.0.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{}=\"{}\"", k, escape_label_value(v));
        }
        out.push('}');
        out
    }
}

/// label 值转义：`\\`、`"`、`\n`。
fn escape_label_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// HELP 文本转义：`\\`、`\n`。
fn escape_help(h: &str) -> String {
    let mut out = String::with_capacity(h.len());
    for c in h.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

/// 数值渲染：NaN/Inf 用 Prometheus 记号，其余走最短往返十进制表示。
fn fmt_f64(v: f64) -> String {
    if v.is_nan() {
        "NaN".to_string()
    } else if v.is_infinite() {
        if v.is_sign_negative() {
            "-Inf".to_string()
        } else {
            "+Inf".to_string()
        }
    } else {
        format!("{v}")
    }
}

/// 桶边界规整：过滤非有限值（+Inf 桶由 count 隐式承担）、升序排序、去重；
/// 空则回落默认桶。
fn normalize_buckets(buckets: &[f64]) -> Vec<f64> {
    let mut bounds: Vec<f64> = buckets.iter().copied().filter(|b| b.is_finite()).collect();
    if bounds.is_empty() {
        bounds.extend_from_slice(DEFAULT_BUCKETS);
    }
    bounds.sort_by(f64::total_cmp);
    bounds.dedup();
    bounds
}

/// 指标类型（决定 `# TYPE` 行与渲染形态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetricKind {
    Counter,
    Gauge,
    Histogram,
}

impl MetricKind {
    fn as_str(self) -> &'static str {
        match self {
            MetricKind::Counter => "counter",
            MetricKind::Gauge => "gauge",
            MetricKind::Histogram => "histogram",
        }
    }
}

/// 单个 histogram series 的可变状态：桶边界 + 累积 counts + sum + count。
#[derive(Debug)]
struct HistogramState {
    /// 升序去重后的有限桶边界；`le="+Inf"` 行不在此列（由 count 承担）。
    buckets: Arc<Vec<f64>>,
    /// 累积计数：counts[i] = 落入第 i 桶及更低桶的观测数。
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

impl HistogramState {
    fn new(buckets: Arc<Vec<f64>>) -> Self {
        Self {
            counts: vec![0; buckets.len()],
            buckets,
            sum: 0.0,
            count: 0,
        }
    }

    /// 记一次观测：所有 bound >= v 的桶计数 +1（累积语义）；NaN 不落桶。
    fn observe(&mut self, v: f64) {
        if v.is_nan() {
            return;
        }
        for (count, bound) in self.counts.iter_mut().zip(self.buckets.iter()) {
            if v <= *bound {
                *count += 1;
            }
        }
        self.sum += v;
        self.count += 1;
    }
}

/// 同名指标 family：help / kind 首次注册生效，series 按 kind 分容器。
struct Family {
    help: String,
    kind: MetricKind,
    values: FamilyValues,
}

enum FamilyValues {
    /// counter / gauge：每 series 一个原子 f64。
    Plain {
        series: HashMap<LabelPair, Arc<AtomicF64>>,
    },
    /// histogram：每 series 一把短锁。
    Histogram {
        series: HashMap<LabelPair, Arc<Mutex<HistogramState>>>,
    },
}

/// 指标注册表：name -> family。线程安全；`global()` 提供进程级单例。
///
/// 所有句柄（[`Counter`] / [`Gauge`] / [`Histogram`]）均为 `Arc` 克隆，
/// 注册表销毁后句柄仍可读写，但不再出现在 `render()` 输出中。
pub struct Registry {
    families: Mutex<HashMap<String, Family>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            families: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the process-wide registry singleton.
    pub fn global() -> &'static Registry {
        static GLOBAL: LazyLock<Registry> = LazyLock::new(Registry::new);
        &GLOBAL
    }

    fn families(&self) -> std::sync::MutexGuard<'_, HashMap<String, Family>> {
        self.families.lock().unwrap()
    }

    /// Registers (or fetches) a counter series.
    ///
    /// Same name + label combination yields the same handle; `help` takes
    /// effect on first registration of the family.
    pub fn counter(&self, name: &str, help: &str, labels: &[(&str, &str)]) -> Counter {
        let key = LabelPair::new(labels);
        let mut families = self.families();
        let family = families.entry(name.to_string()).or_insert_with(|| Family {
            help: help.to_string(),
            kind: MetricKind::Counter,
            values: FamilyValues::Plain {
                series: HashMap::new(),
            },
        });
        match &mut family.values {
            FamilyValues::Plain { series } => Counter(
                series
                    .entry(key)
                    .or_insert_with(|| Arc::new(AtomicF64::new(0.0)))
                    .clone(),
            ),
            // 类型冲突：返回游离句柄，不污染既有 histogram family。
            FamilyValues::Histogram { .. } => Counter(Arc::new(AtomicF64::new(0.0))),
        }
    }

    /// Registers (or fetches) a gauge series.
    ///
    /// Same name + label combination yields the same handle; `help` takes
    /// effect on first registration of the family.
    pub fn gauge(&self, name: &str, help: &str, labels: &[(&str, &str)]) -> Gauge {
        let key = LabelPair::new(labels);
        let mut families = self.families();
        let family = families.entry(name.to_string()).or_insert_with(|| Family {
            help: help.to_string(),
            kind: MetricKind::Gauge,
            values: FamilyValues::Plain {
                series: HashMap::new(),
            },
        });
        match &mut family.values {
            FamilyValues::Plain { series } => Gauge(
                series
                    .entry(key)
                    .or_insert_with(|| Arc::new(AtomicF64::new(0.0)))
                    .clone(),
            ),
            // 类型冲突：返回游离句柄，不污染既有 histogram family。
            FamilyValues::Histogram { .. } => Gauge(Arc::new(AtomicF64::new(0.0))),
        }
    }

    /// Registers (or fetches) a histogram series with the given bucket
    /// bounds (empty slice falls back to the default buckets).
    ///
    /// Bucket bounds are normalized (non-finite values dropped, sorted,
    /// deduplicated); the `+Inf` bucket is implicit. Same name + label
    /// combination yields the same handle; bucket bounds and `help` take
    /// effect on first registration of the series / family.
    pub fn histogram(
        &self,
        name: &str,
        help: &str,
        labels: &[(&str, &str)],
        buckets: &[f64],
    ) -> Histogram {
        let bounds = Arc::new(normalize_buckets(buckets));
        let key = LabelPair::new(labels);
        let mut families = self.families();
        let family = families.entry(name.to_string()).or_insert_with(|| Family {
            help: help.to_string(),
            kind: MetricKind::Histogram,
            values: FamilyValues::Histogram {
                series: HashMap::new(),
            },
        });
        match &mut family.values {
            FamilyValues::Histogram { series } => Histogram(
                series
                    .entry(key)
                    .or_insert_with(|| Arc::new(Mutex::new(HistogramState::new(bounds.clone()))))
                    .clone(),
            ),
            // 类型冲突：返回游离句柄，不污染既有 counter/gauge family。
            FamilyValues::Plain { .. } => {
                Histogram(Arc::new(Mutex::new(HistogramState::new(bounds))))
            }
        }
    }

    /// Renders all metrics in the Prometheus text format (version 0.0.4).
    ///
    /// Families are ordered by name; series within a family by sorted
    /// labels. Registry lock is held briefly for snapshotting only.
    pub fn render(&self) -> String {
        let families = self.families();
        let mut names: Vec<&String> = families.keys().collect();
        names.sort();
        let mut out = String::new();
        for name in names {
            let family = &families[name];
            let _ = writeln!(out, "# HELP {} {}", name, escape_help(&family.help));
            let _ = writeln!(out, "# TYPE {} {}", name, family.kind.as_str());
            match &family.values {
                FamilyValues::Plain { series } => {
                    let mut entries: Vec<(&LabelPair, &Arc<AtomicF64>)> = series.iter().collect();
                    entries.sort_by(|a, b| a.0.cmp(b.0));
                    for (labels, value) in entries {
                        let _ = writeln!(
                            out,
                            "{}{} {}",
                            name,
                            labels.render(),
                            fmt_f64(value.load())
                        );
                    }
                }
                FamilyValues::Histogram { series } => {
                    let mut entries: Vec<(&LabelPair, &Arc<Mutex<HistogramState>>)> =
                        series.iter().collect();
                    entries.sort_by(|a, b| a.0.cmp(b.0));
                    for (labels, state) in entries {
                        // 每 series 短锁：快照即释放，锁外无长操作。
                        render_histogram(&mut out, name, labels, &state.lock().unwrap());
                    }
                }
            }
        }
        out
    }
}

/// 渲染单个 histogram series：`_bucket`（含 `le="+Inf"` 行）、`_sum`、`_count`。
fn render_histogram(out: &mut String, name: &str, labels: &LabelPair, state: &HistogramState) {
    for (bound, count) in state.buckets.iter().zip(state.counts.iter()) {
        let _ = writeln!(
            out,
            "{}_bucket{} {}",
            name,
            bucket_labels(labels, &fmt_f64(*bound)),
            count
        );
    }
    let _ = writeln!(
        out,
        "{}_bucket{} {}",
        name,
        bucket_labels(labels, "+Inf"),
        state.count
    );
    let _ = writeln!(out, "{}_sum{} {}", name, labels.render(), fmt_f64(state.sum));
    let _ = writeln!(out, "{}_count{} {}", name, labels.render(), state.count);
}

/// `name_bucket` 行标签串：series 标签在前，`le` 追加在后。
fn bucket_labels(labels: &LabelPair, le: &str) -> String {
    if labels.0.is_empty() {
        return format!("{{le=\"{le}\"}}");
    }
    let mut s = labels.render();
    s.pop(); // 去掉收尾 `}`，接 `,le="..."}`
    let _ = write!(s, ",le=\"{le}\"}}");
    s
}

/// Monotonic counter. Cloning shares the same series.
#[derive(Clone, Debug)]
pub struct Counter(Arc<AtomicF64>);

impl Counter {
    /// Increments by 1.
    pub fn inc(&self) {
        self.inc_by(1.0);
    }

    /// Increments by `v` (may be negative, though counters are meant to be monotonic).
    pub fn inc_by(&self, v: f64) {
        self.0.fetch_add(v);
    }

    /// Returns the current value.
    pub fn get(&self) -> f64 {
        self.0.load()
    }
}

/// Gauge holding an arbitrary f64 value. Cloning shares the same series.
#[derive(Clone, Debug)]
pub struct Gauge(Arc<AtomicF64>);

impl Gauge {
    /// Sets the value.
    pub fn set(&self, v: f64) {
        self.0.store(v);
    }

    /// Increments by 1.
    pub fn inc(&self) {
        self.0.fetch_add(1.0);
    }

    /// Decrements by 1.
    pub fn dec(&self) {
        self.0.fetch_add(-1.0);
    }

    /// Returns the current value.
    pub fn get(&self) -> f64 {
        self.0.load()
    }
}

/// Histogram with fixed bucket bounds. Cloning shares the same series.
#[derive(Clone, Debug)]
pub struct Histogram(Arc<Mutex<HistogramState>>);

impl Histogram {
    /// Records one observation.
    pub fn observe(&self, v: f64) {
        self.0.lock().unwrap().observe(v);
    }
}
