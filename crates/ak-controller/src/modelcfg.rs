//! 模型配置：从 Kubernetes 对象里解析出一个 Pod 调模型时用的参数。
//!
//! 按顺序叠加（后面的覆盖前面的）：
//! 1. 默认：设置了 `AK_LLM_CMD` 时 provider=cmd，否则 provider=mock；
//! 2. 集群默认：`ak-system` 命名空间里名为 `ak-model` 的 ConfigMap；
//! 3. Pod 所在命名空间的 `ak-model` ConfigMap（Pod 注解 `model.ak.dev/config` 可以换成同命名空间里的另一个名字）；
//! 4. Pod 的注解 `model.ak.dev/<键>`：只能改不涉及密钥和地址的部分，预算和上限只能往小改。
//!
//! API 密钥来自 Secret：`apiKeySecret: 名字/键`，Secret 和写这一项的 ConfigMap 在同一个命名空间。
//! 只有 `ak-system` 的 ConfigMap 可以用 `apiKeyEnv` 从 akd 自己的环境变量取密钥。
use crate::model::{Endpoint, Provider};
use crate::state::State;
use std::time::Duration;

pub const CONFIGMAP: &str = "ak-model";
pub const SYSTEM_NS: &str = "ak-system";
pub const ANN: &str = "model.ak.dev/";

/// Pod 导出给模型的 AgentScript 词
#[derive(Debug, Clone, PartialEq)]
pub struct WordTool {
    pub name: String,
    pub params: Vec<String>,
    pub description: String,
}

/// 一个 Pod 调模型时的完整配置。
#[derive(Debug, Clone)]
pub struct Config {
    pub ep: Endpoint,
    pub system: Option<String>,
    /// 上下文窗口（估算的 token 数），超过就丢掉或者总结最早的几轮
    pub context_tokens: u64,
    /// 超过上下文窗口时总结（true）还是直接丢掉（false）
    pub summarize: bool,
    /// 每百万 token 的价格（美元）
    pub price_in: f64,
    pub price_out: f64,
    /// 每个命名空间每分钟最多调几次（0 不限）
    pub rate_per_min: u32,
    pub ns_budget_usd: Option<f64>,
    pub ns_budget_tokens: Option<u64>,
    pub pod_budget_usd: Option<f64>,
    pub pod_budget_tokens: Option<u64>,
    /// Agent 循环最多几步（一步 = 一次模型调用）
    pub max_steps: u32,
    /// 模型可以调用的内置工具（组名或工具名，见 `harness::builtin_tools`）
    pub tools: Vec<String>,
    pub words: Vec<WordTool>,
    /// MCP 服务器：(名字, URL)
    pub mcp: Vec<(String, String)>,
    /// 每一步也写进 Pod 的实时输出
    pub log_steps: bool,
    /// 配置从哪来（describe / 记录里给人看的）
    pub source: String,
    /// `budgets` / `model.ak.dev/budgets`：按命名空间、Pod、模型，累计、按天、按月（UTC）、滚动窗口或账单周期的预算
    pub budgets: Vec<Budget>,
    /// 上下文窗口是配置里写的（否则按模型的上下文长度表定）
    pub context_explicit: bool,
    /// 每个命名空间每分钟最多多少 token（0 不限）：发之前按估算的输入占位，回来以后按实际的输入加输出算
    pub tokens_per_min: u64,
    /// 账单周期从每月的第几天开始（1–28，UTC），`billing` 窗口的预算按它算
    pub billing_day: u32,
    /// stdio 的 MCP 服务器：（名字，命令），只有 `ak-system/ak-model` 的 `mcpStdio` 能登记
    pub mcp_stdio: Vec<(String, String)>,
    /// MCP 服务器发来的 `sampling/createMessage` 用这个 Pod 的模型配置回答（记 Pod 的账）
    pub mcp_sampling: bool,
}

/// 预算管的是哪个账本
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BudgetScope {
    Namespace,
    Pod,
    /// 这个命名空间里用某个 provider/model 的调用
    Model,
}

/// 预算的时间窗口（UTC 的自然日、自然月；最近 N 个小时的滚动窗口；从 `billingCycleDay` 开始的账单周期）
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Period {
    Total,
    Daily,
    Monthly,
    /// 最近 N 个小时（按小时计，含现在这个小时；最长 31 天）
    Rolling(u64),
    /// 账单周期：每月从第 `billingCycleDay` 天开始
    Billing,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unit {
    Usd,
    Tokens,
    Calls,
}

/// 一条预算：`namespace/daily/usd=5`
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    pub scope: BudgetScope,
    pub period: Period,
    pub unit: Unit,
    pub limit: f64,
}

impl BudgetScope {
    pub fn name(self) -> &'static str {
        match self {
            BudgetScope::Namespace => "namespace",
            BudgetScope::Pod => "pod",
            BudgetScope::Model => "model",
        }
    }
}
impl Period {
    pub fn label(self) -> String {
        match self {
            Period::Total => "total".into(),
            Period::Daily => "daily".into(),
            Period::Monthly => "monthly".into(),
            Period::Rolling(h) if h % 24 == 0 => format!("rolling-{}d", h / 24),
            Period::Rolling(h) => format!("rolling-{h}h"),
            Period::Billing => "billing".into(),
        }
    }
    /// `rolling-24h` / `rolling-7d`
    fn rolling(v: &str) -> Option<Period> {
        let n = v.strip_prefix("rolling-")?;
        let (num, mul) = if let Some(x) = n.strip_suffix('h') {
            (x, 1)
        } else if let Some(x) = n.strip_suffix('d') {
            (x, 24)
        } else {
            return None;
        };
        let h = num.parse::<u64>().ok()?.checked_mul(mul)?;
        (1..=31 * 24).contains(&h).then_some(Period::Rolling(h))
    }
}
impl Unit {
    pub fn name(self) -> &'static str {
        match self {
            Unit::Usd => "usd",
            Unit::Tokens => "tokens",
            Unit::Calls => "calls",
        }
    }
}

/// 时间窗口的名字：total、daily（day）、monthly（month）、billing、rolling-Nh / rolling-Nd
pub fn parse_period(p: &str) -> Option<Period> {
    match p {
        "total" => Some(Period::Total),
        "daily" | "day" => Some(Period::Daily),
        "monthly" | "month" => Some(Period::Monthly),
        "billing" | "cycle" => Some(Period::Billing),
        p => Period::rolling(p),
    }
}

/// `范围/窗口/单位=上限`，用 `,` `;` 或换行分隔：范围是 namespace（ns）、pod、model，
/// 窗口是 total、daily（day）、monthly（month）、rolling-Nh / rolling-Nd（最近 N 小时 / 天，最长 31 天）、
/// billing（账单周期，按 `billingCycleDay`），单位是 usd、tokens、calls。
pub fn parse_budgets(v: &str) -> Result<Vec<Budget>, String> {
    let mut out = Vec::new();
    for item in v
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        let bad = || {
            format!(
                "bad budget {item:?} (want scope/period/unit=limit, e.g. namespace/daily/usd=5)"
            )
        };
        let (spec, lim) = item.split_once('=').ok_or_else(bad)?;
        let parts: Vec<&str> = spec.trim().split('/').map(str::trim).collect();
        let [sc, pe, un] = parts.as_slice() else {
            return Err(bad());
        };
        let scope = match *sc {
            "namespace" | "ns" => BudgetScope::Namespace,
            "pod" => BudgetScope::Pod,
            "model" => BudgetScope::Model,
            _ => return Err(bad()),
        };
        let period = match *pe {
            "total" => Period::Total,
            "daily" | "day" => Period::Daily,
            "monthly" | "month" => Period::Monthly,
            "billing" | "cycle" => Period::Billing,
            p => Period::rolling(p).ok_or_else(bad)?,
        };
        let unit = match *un {
            "usd" | "USD" => Unit::Usd,
            "tokens" => Unit::Tokens,
            "calls" => Unit::Calls,
            _ => return Err(bad()),
        };
        let limit: f64 = lim.trim().parse().map_err(|_| bad())?;
        if !(limit >= 0.0 && limit.is_finite()) {
            return Err(bad());
        }
        out.push(Budget {
            scope,
            period,
            unit,
            limit,
        });
    }
    Ok(out)
}

impl Default for Config {
    fn default() -> Self {
        Config {
            ep: Endpoint::default(),
            system: None,
            context_tokens: 8000,
            summarize: false,
            price_in: 0.0,
            price_out: 0.0,
            rate_per_min: 0,
            ns_budget_usd: None,
            ns_budget_tokens: None,
            pod_budget_usd: None,
            pod_budget_tokens: None,
            max_steps: 8,
            tools: Vec::new(),
            words: Vec::new(),
            mcp: Vec::new(),
            log_steps: false,
            source: "default".into(),
            budgets: Vec::new(),
            context_explicit: false,
            tokens_per_min: 0,
            billing_day: 1,
            mcp_stdio: Vec::new(),
            mcp_sampling: false,
        }
    }
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn list(v: &str) -> Vec<String> {
    v.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

/// `名字(参数1,参数2): 说明`，用 `;` 或换行分隔。
pub fn parse_words(v: &str) -> Result<Vec<WordTool>, String> {
    let mut out = Vec::new();
    for item in v
        .split([';', '\n'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        // 说明在签名后面的 `:`（参数表里的 `:` 是类型）
        let (sig, desc) = match item.find(')') {
            Some(close) if item[..close].contains('(') => {
                let rest = &item[close + 1..];
                (
                    &item[..=close],
                    rest.trim_start().strip_prefix(':').unwrap_or(rest),
                )
            }
            _ => item.split_once(':').unwrap_or((item, "")),
        };
        let sig = sig.trim();
        let (name, params) = match sig.split_once('(') {
            Some((n, p)) => (
                n.trim(),
                p.trim_end_matches(')')
                    .split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from)
                    .collect(),
            ),
            None => (sig, Vec::new()),
        };
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(format!("bad word tool {item:?}"));
        }
        if params.len() > 8 {
            return Err(format!("word tool {name}: at most 8 parameters"));
        }
        // 参数可以写类型：n:int、ratio:number、on:bool、items:list、opts:object、x:any（默认 string）
        for p in &params {
            if let Some((n, t)) = p.split_once(':') {
                let ok = [
                    "string", "str", "int", "integer", "number", "float", "bool", "boolean",
                    "list", "array", "map", "object", "any",
                ]
                .contains(&t.trim());
                if n.trim().is_empty() || !ok {
                    return Err(format!(
                        "word tool {name}: bad parameter {p:?} (types: string, int, number, bool, list, object, any)"
                    ));
                }
            }
        }
        out.push(WordTool {
            name: name.into(),
            params,
            description: desc.trim().into(),
        });
    }
    Ok(out)
}

/// `名字=URL`，逗号或换行分隔。URL 是 `http(s)://…`（Streamable HTTP）、`sse+http(s)://…`（老的 HTTP+SSE）
/// 或者 `stdio:名字`（集群管理员在 `mcpStdio` 里登记的命令）。
pub fn parse_mcp(v: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for item in v
        .split([',', '\n'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        let (n, u) = item
            .split_once('=')
            .ok_or_else(|| format!("bad MCP server {item:?} (want name=url)"))?;
        let n = n.trim();
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!("bad MCP server name {n:?}"));
        }
        let u = u.trim();
        if let Some(cmd) = u.strip_prefix("stdio:") {
            if cmd.is_empty() || !cmd.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Err(format!(
                    "bad stdio MCP server reference {u:?} (want stdio:name)"
                ));
            }
        } else {
            crate::model::split_url(u.strip_prefix("sse+").unwrap_or(u))?;
        }
        out.push((n.into(), u.into()));
    }
    Ok(out)
}

fn f64_of(k: &str, v: &str) -> Result<f64, String> {
    v.trim()
        .parse::<f64>()
        .ok()
        .filter(|x| x.is_finite() && *x >= 0.0)
        .ok_or_else(|| format!("{k}: not a non-negative number: {v:?}"))
}

fn u64_of(k: &str, v: &str) -> Result<u64, String> {
    v.trim()
        .parse::<u64>()
        .map_err(|_| format!("{k}: not a whole number: {v:?}"))
}

fn min_opt<T: PartialOrd + Copy>(a: Option<T>, b: T) -> Option<T> {
    Some(match a {
        Some(x) if x < b => x,
        _ => b,
    })
}

/// 把一个 ConfigMap 的内容叠加上去。`ns` 是 ConfigMap 所在的命名空间（Secret 也在这里找）。
pub fn apply_map(
    s: &State,
    c: &mut Config,
    ns: &str,
    data: &[(String, String)],
) -> Result<(), String> {
    for (k, v) in data {
        let v = v.as_str();
        match k.as_str() {
            "provider" => {
                c.ep.provider =
                    Provider::parse(v).ok_or_else(|| format!("unknown provider {v:?}"))?
            }
            "model" => c.ep.model = v.trim().into(),
            "baseURL" | "baseUrl" | "base_url" => c.ep.base_url = v.trim().into(),
            "apiKeySecret" => {
                let (name, key) = v.trim().split_once('/').unwrap_or((v.trim(), "apiKey"));
                let sec = s
                    .secrets
                    .get(&(ns.to_string(), name.to_string()))
                    .ok_or_else(|| format!("secret {ns}/{name} (apiKeySecret) not found"))?;
                let val = sec
                    .data
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.trim().to_string())
                    .ok_or_else(|| format!("secret {ns}/{name} has no key {key:?}"))?;
                c.ep.api_key = Some(val);
            }
            "apiKeyEnv" if ns == SYSTEM_NS => {
                c.ep.api_key = std::env::var(v.trim()).ok().filter(|x| !x.is_empty());
                if c.ep.api_key.is_none() {
                    return Err(format!("apiKeyEnv: akd has no environment variable {v:?}"));
                }
            }
            "apiKeyEnv" => {
                return Err(format!(
                    "apiKeyEnv is only honoured in the {SYSTEM_NS}/{CONFIGMAP} ConfigMap"
                ))
            }
            "maxTokens" => c.ep.max_tokens = u64_of(k, v)?.clamp(1, 1_000_000),
            "temperature" => c.ep.temperature = Some(f64_of(k, v)?),
            "systemPrompt" => c.system = Some(v.to_string()).filter(|x| !x.trim().is_empty()),
            "timeoutSeconds" => {
                c.ep.timeout = Duration::from_secs(u64_of(k, v)?.clamp(1, 3600));
            }
            "retries" => c.ep.retries = u64_of(k, v)?.min(10) as u32,
            "stream" => c.ep.stream = truthy(v),
            "contextTokens" => {
                c.context_tokens = u64_of(k, v)?.max(256);
                c.context_explicit = true;
            }
            "tokensPerMinute" => c.tokens_per_min = u64_of(k, v)?,
            "billingCycleDay" => {
                let d = u64_of(k, v)?;
                if !(1..=28).contains(&d) {
                    return Err(format!("{k}: must be between 1 and 28, got {d}"));
                }
                c.billing_day = d as u32;
            }
            "contextStrategy" => c.summarize = v.trim() == "summarize",
            "priceInputPerMTok" => c.price_in = f64_of(k, v)?,
            "priceOutputPerMTok" => c.price_out = f64_of(k, v)?,
            "rateLimitPerMinute" => c.rate_per_min = u64_of(k, v)?.min(1_000_000) as u32,
            "budgetUSD" => c.ns_budget_usd = Some(f64_of(k, v)?),
            "budgetTokens" => c.ns_budget_tokens = Some(u64_of(k, v)?),
            "podBudgetUSD" => c.pod_budget_usd = Some(f64_of(k, v)?),
            "podBudgetTokens" => c.pod_budget_tokens = Some(u64_of(k, v)?),
            // 命名空间的 ConfigMap 的预算加在集群默认的后面（都要满足）
            "budgets" => c.budgets.extend(parse_budgets(v)?),
            "maxSteps" => c.max_steps = u64_of(k, v)?.clamp(1, 100) as u32,
            "tools" => c.tools = list(v),
            "mcpServers" => c.mcp = parse_mcp(v)?,
            "mcpStdio" if ns == SYSTEM_NS => {
                c.mcp_stdio.clear();
                for item in v.split(['\n', ';']).map(str::trim).filter(|x| !x.is_empty()) {
                    let (n, cmd) = item
                        .split_once('=')
                        .ok_or_else(|| format!("bad mcpStdio entry {item:?} (want name=command)"))?;
                    let n = n.trim();
                    if n.is_empty() || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                        return Err(format!("bad mcpStdio name {n:?}"));
                    }
                    if cmd.trim().is_empty() {
                        return Err(format!("mcpStdio {n}: empty command"));
                    }
                    c.mcp_stdio.push((n.into(), cmd.trim().into()));
                }
            }
            "mcpStdio" => {
                return Err(format!(
                    "mcpStdio is only honoured in the {SYSTEM_NS}/{CONFIGMAP} ConfigMap (the command runs on the akd host)"
                ))
            }
            "mcpSampling" => c.mcp_sampling = truthy(v),
            "logSteps" => c.log_steps = truthy(v),
            "command" => c.ep.cmd = Some(v.to_string()),
            _ => {}
        }
    }
    Ok(())
}

/// 一个 Pod 的注解叠加上去（只有不涉及密钥、地址的键；上限和预算只能往小改）。
pub fn apply_annotations(c: &mut Config, ann: &[(String, String)]) -> Result<(), String> {
    for (k, v) in ann {
        let Some(k) = k.strip_prefix(ANN) else {
            continue;
        };
        let v = v.as_str();
        match k {
            "model" => c.ep.model = v.trim().into(),
            "max-tokens" => c.ep.max_tokens = c.ep.max_tokens.min(u64_of(k, v)?.max(1)),
            "temperature" => c.ep.temperature = Some(f64_of(k, v)?),
            "system-prompt" => c.system = Some(v.to_string()).filter(|x| !x.trim().is_empty()),
            "stream" => c.ep.stream = truthy(v),
            "context-tokens" => {
                let n = u64_of(k, v)?.max(256);
                c.context_tokens = if c.context_explicit {
                    c.context_tokens.min(n)
                } else {
                    n
                };
                c.context_explicit = true;
            }
            "tokens-per-minute" => {
                let n = u64_of(k, v)?;
                c.tokens_per_min = if c.tokens_per_min == 0 {
                    n
                } else {
                    c.tokens_per_min.min(n)
                };
            }
            "context-strategy" => c.summarize = v.trim() == "summarize",
            "max-steps" => c.max_steps = c.max_steps.min(u64_of(k, v)?.max(1) as u32),
            "tools" => c.tools = list(v),
            "words" => c.words = parse_words(v)?,
            "mcp" => c.mcp = parse_mcp(v)?,
            "mcp-sampling" => c.mcp_sampling = truthy(v),
            "budget-usd" => c.pod_budget_usd = min_opt(c.pod_budget_usd, f64_of(k, v)?),
            "budget-tokens" => c.pod_budget_tokens = min_opt(c.pod_budget_tokens, u64_of(k, v)?),
            "log-steps" => c.log_steps = truthy(v),
            // 注解只能再加预算（每条都要满足，所以只会更紧）
            "budgets" => c.budgets.extend(parse_budgets(v)?),
            "config" => {}
            other => return Err(format!("unknown annotation {ANN}{other}")),
        }
    }
    Ok(())
}

/// 解析任务 `id` 的模型配置。
pub fn resolve(s: &State, id: u64) -> Result<Config, String> {
    let t = s.tasks.get(&id).ok_or("task not found")?;
    let ns = t.meta.namespace.clone();
    let ann: Vec<(String, String)> = s
        .annotations
        .get(&("Pod".to_string(), ns.clone(), t.meta.name.clone()))
        .cloned()
        .unwrap_or_default();
    resolve_with(s, &ns, &ann)
}

/// 一个命名空间的配置（集群默认 + 命名空间的 ConfigMap，没有 Pod 的注解），`GET /budgets/<ns>` 用。
pub fn resolve_ns(s: &State, ns: &str) -> Result<Config, String> {
    resolve_with(s, ns, &[])
}

/// 给定注解时的配置（决策回放用：Pod 自己的注解，或者 `model.ak.dev/config` 点名另一个 ConfigMap）
pub fn resolve_with_annotations(
    s: &State,
    ns: &str,
    ann: &[(String, String)],
) -> Result<Config, String> {
    resolve_with(s, ns, ann)
}

fn resolve_with(s: &State, ns: &str, ann: &[(String, String)]) -> Result<Config, String> {
    let ns = ns.to_string();
    let mut c = Config::default();
    if let Ok(cmd) = std::env::var("AK_LLM_CMD") {
        if !cmd.trim().is_empty() {
            c.ep.provider = Provider::Cmd;
            c.ep.model = "cmd".into();
            c.ep.cmd = Some(cmd);
            // 命令自己负责重试（以前的 ask 也不重试）
            c.ep.retries = 0;
            c.source = "AK_LLM_CMD".into();
        }
    }
    let mut sources = Vec::new();
    if let Some(cm) = s
        .configmaps
        .get(&(SYSTEM_NS.to_string(), CONFIGMAP.to_string()))
    {
        apply_map(s, &mut c, SYSTEM_NS, &cm.data)
            .map_err(|e| format!("{SYSTEM_NS}/{CONFIGMAP}: {e}"))?;
        sources.push(format!("configmap {SYSTEM_NS}/{CONFIGMAP}"));
    }
    let name = ann
        .iter()
        .find(|(k, _)| k == "model.ak.dev/config")
        .map(|(_, v)| v.trim().to_string());
    let cm_name = name.clone().unwrap_or_else(|| CONFIGMAP.to_string());
    if ns != SYSTEM_NS || cm_name != CONFIGMAP {
        match s.configmaps.get(&(ns.clone(), cm_name.clone())) {
            Some(cm) => {
                // 命名空间自己的配置换了提供方或地址时，不继承集群默认的密钥（免得把它发到别处）
                let before = (c.ep.provider, c.ep.base_url.clone());
                apply_map(s, &mut c, &ns, &cm.data).map_err(|e| format!("{ns}/{cm_name}: {e}"))?;
                let own_key = cm.data.iter().any(|(k, _)| k == "apiKeySecret");
                if !own_key && (c.ep.provider, c.ep.base_url.clone()) != before {
                    c.ep.api_key = None;
                }
                sources.push(format!("configmap {ns}/{cm_name}"));
            }
            None if name.is_some() => {
                return Err(format!("model config: configmap {ns}/{cm_name} not found"))
            }
            None => {}
        }
    }
    apply_annotations(&mut c, ann).map_err(|e| format!("pod annotations: {e}"))?;
    if ann.iter().any(|(k, _)| k.starts_with(ANN)) {
        sources.push("pod annotations".into());
    }
    if !sources.is_empty() {
        c.source = sources.join(" + ");
    }
    // 上下文窗口：表里有这个模型时，没写的按它的上下文长度减去回答的 token，写了的不超过它
    if let Some(w) = crate::tokens::context_window(&c.ep.model) {
        let usable = w.saturating_sub(c.ep.max_tokens).max(256);
        c.context_tokens = if c.context_explicit {
            c.context_tokens.min(usable)
        } else {
            usable
        };
    }
    if c.ep.provider == Provider::Cmd && c.ep.cmd.is_none() {
        return Err(
            "provider cmd needs a command (AK_LLM_CMD or the ConfigMap's command key)".into(),
        );
    }
    if matches!(c.ep.provider, Provider::Anthropic | Provider::OpenAi) && c.ep.model.is_empty() {
        return Err("model config: no model set".into());
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(p: &[(&str, &str)]) -> Vec<(String, String)> {
        p.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn words_and_mcp() {
        let w = parse_words("lookup(city): weather for a city; ping: says pong").unwrap();
        assert_eq!(w[0].name, "lookup");
        assert_eq!(w[0].params, vec!["city"]);
        assert_eq!(w[1].params, Vec::<String>::new());
        assert_eq!(w[1].description, "says pong");
        assert!(parse_words("bad name: x").is_err());
        let w = parse_words("scale(n:int, by:number, on:bool, xs:list): scales; z: zed").unwrap();
        assert_eq!(
            w[0].params,
            vec!["n:int", "by:number", "on:bool", "xs:list"]
        );
        assert_eq!(w[0].description, "scales");
        assert_eq!(w[1].description, "zed");
        assert!(parse_words("f(n:complex)").is_err());
        let m = parse_mcp("wx=http://127.0.0.1:9/mcp, docs=https://d.example/mcp").unwrap();
        assert_eq!(m[1], ("docs".into(), "https://d.example/mcp".into()));
        assert!(parse_mcp("x").is_err());
        let m = parse_mcp("a=stdio:fs, b=sse+http://h:1/sse").unwrap();
        assert_eq!(m[0].1, "stdio:fs");
        assert!(parse_mcp("a=stdio:/bin/sh").is_err());
        let s = State::default();
        let mut c = Config::default();
        apply_map(
            &s,
            &mut c,
            SYSTEM_NS,
            &kv(&[("mcpStdio", "fs=python3 srv.py --stdio\ngit = git-mcp")]),
        )
        .unwrap();
        assert_eq!(
            c.mcp_stdio,
            vec![
                ("fs".into(), "python3 srv.py --stdio".into()),
                ("git".into(), "git-mcp".into())
            ]
        );
        assert!(apply_map(&s, &mut c, "team", &kv(&[("mcpStdio", "x=sh")])).is_err());
    }

    #[test]
    fn layering_and_limits() {
        let mut s = State::default();
        s.secrets.insert(
            ("team".into(), "llm".into()),
            crate::k8s::Secret {
                meta: Default::default(),
                kind: "Opaque".into(),
                data: kv(&[("apiKey", "sk-team\n")]),
                created: 0,
            },
        );
        let mut c = Config::default();
        apply_map(
            &s,
            &mut c,
            "team",
            &kv(&[
                ("provider", "anthropic"),
                ("model", "claude-x"),
                ("apiKeySecret", "llm/apiKey"),
                ("maxTokens", "500"),
                ("podBudgetUSD", "1.5"),
                ("maxSteps", "6"),
                ("priceInputPerMTok", "3"),
            ]),
        )
        .unwrap();
        assert_eq!(c.ep.api_key.as_deref(), Some("sk-team"));
        assert!(!format!("{c:?}").contains("sk-team"));
        apply_annotations(
            &mut c,
            &kv(&[
                ("model.ak.dev/max-tokens", "9000"),
                ("model.ak.dev/budget-usd", "0.5"),
                ("model.ak.dev/max-steps", "50"),
                ("model.ak.dev/tools", "kv, http"),
                ("other.io/x", "ignored"),
            ]),
        )
        .unwrap();
        // 注解只能往小改
        assert_eq!(c.ep.max_tokens, 500);
        assert_eq!(c.pod_budget_usd, Some(0.5));
        assert_eq!(c.max_steps, 6);
        assert_eq!(c.tools, vec!["kv", "http"]);
        assert!(
            apply_annotations(&mut c, &kv(&[("model.ak.dev/base-url", "http://evil")])).is_err()
        );
        assert!(apply_map(&s, &mut c, "team", &kv(&[("apiKeyEnv", "HOME")])).is_err());
        assert!(apply_map(&s, &mut c, "team", &kv(&[("apiKeySecret", "nope/k")])).is_err());
    }

    #[test]
    fn budgets_parse_and_only_add_up() {
        let b = parse_budgets(
            "namespace/daily/usd=5, model/monthly/tokens=2000000;\npod/total/calls=3",
        )
        .unwrap();
        assert_eq!(b.len(), 3);
        assert_eq!(
            b[0],
            Budget {
                scope: BudgetScope::Namespace,
                period: Period::Daily,
                unit: Unit::Usd,
                limit: 5.0
            }
        );
        assert_eq!(
            (b[1].scope, b[1].period, b[1].unit),
            (BudgetScope::Model, Period::Monthly, Unit::Tokens)
        );
        assert_eq!(
            (b[2].scope, b[2].period, b[2].unit),
            (BudgetScope::Pod, Period::Total, Unit::Calls)
        );
        assert_eq!(
            parse_budgets("ns/day/usd=1").unwrap()[0].period,
            Period::Daily
        );
        for bad in [
            "namespace/daily=5",
            "team/daily/usd=1",
            "pod/weekly/usd=1",
            "pod/daily/eur=1",
            "pod/daily/usd=-1",
            "pod/daily/usd=x",
        ] {
            assert!(parse_budgets(bad).is_err(), "{bad}");
        }
        // 注解只能再加：集群的一条加上 Pod 的一条，两条都要满足
        let mut c = Config::default();
        c.budgets = parse_budgets("namespace/monthly/usd=100").unwrap();
        apply_annotations(
            &mut c,
            &kv(&[("model.ak.dev/budgets", "pod/daily/calls=10")]),
        )
        .unwrap();
        assert_eq!(c.budgets.len(), 2);
        assert!(apply_annotations(&mut c, &kv(&[("model.ak.dev/budgets", "bogus")])).is_err());
        // 滚动窗口和账单周期
        let b =
            parse_budgets("ns/rolling-24h/usd=1, pod/rolling-7d/calls=5, model/billing/tokens=9")
                .unwrap();
        assert_eq!(b[0].period, Period::Rolling(24));
        assert_eq!(b[1].period, Period::Rolling(168));
        assert_eq!(b[1].period.label(), "rolling-7d");
        assert_eq!(b[2].period, Period::Billing);
        for bad in [
            "ns/rolling-0h/usd=1",
            "ns/rolling-40d/usd=1",
            "ns/rolling-5/usd=1",
        ] {
            assert!(parse_budgets(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn context_window_from_the_model_table() {
        let mut s = State::default();
        let cm = |data: &[(&str, &str)]| crate::k8s::ConfigMap {
            meta: Default::default(),
            data: kv(data),
            created: 0,
        };
        s.configmaps.insert(
            ("t".into(), CONFIGMAP.into()),
            cm(&[
                ("provider", "openai"),
                ("model", "gpt-4"),
                ("maxTokens", "1000"),
            ]),
        );
        let c = resolve_ns(&s, "t").unwrap();
        assert_eq!(c.context_tokens, 8192 - 1000);
        // 写了的不超过模型的上下文长度
        s.configmaps.insert(
            ("t".into(), CONFIGMAP.into()),
            cm(&[
                ("provider", "openai"),
                ("model", "gpt-4"),
                ("maxTokens", "1000"),
                ("contextTokens", "100000"),
                ("tokensPerMinute", "5000"),
                ("billingCycleDay", "15"),
            ]),
        );
        let c = resolve_ns(&s, "t").unwrap();
        assert_eq!(c.context_tokens, 7192);
        assert_eq!((c.tokens_per_min, c.billing_day), (5000, 15));
        let mut c2 = c.clone();
        apply_annotations(&mut c2, &kv(&[("model.ak.dev/tokens-per-minute", "9000")])).unwrap();
        assert_eq!(c2.tokens_per_min, 5000);
        assert!(apply_map(&s, &mut c2, "t", &kv(&[("billingCycleDay", "31")])).is_err());
        // 不认识的模型照旧 8000
        assert_eq!(resolve_ns(&s, "other").unwrap().context_tokens, 8000);
    }
}
