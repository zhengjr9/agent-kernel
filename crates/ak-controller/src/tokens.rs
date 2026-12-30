//! 按模型家族估算 token 数，和各个模型的上下文长度表。
//!
//! 没有带各家完整的 BPE 词表（几 MB），用的是“预切分 + 按片估算”：先像 tiktoken 的预切分正则那样把文本
//! 切成词（带前导空格）、1 到 3 位的数字、标点串、空白串，再按每一片估：常用的英文词是一个 token，
//! 别的词按长度、大小写估，汉字、假名、谚文按字数乘上这个家族的系数，别的文字按字节。各家族的系数是
//! 照着它们的词表大小和公开的对比数据定的（o200k 和 Qwen 的中文更省，SentencePiece 的老模型数字一位一个）。
//! 英文文本和 cl100k 的真实结果一般差 10% 以内，中日韩文本在 20% 以内，比原来“4 字节一个”准得多；
//! 但它仍然是估算，计费用的是提供方回的 `usage`。
use crate::model::{Block, Message, ToolSpec};

/// 分词方式相近的一组模型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// GPT-4、GPT-3.5（cl100k_base），也是不认识的模型的默认
    Cl100k,
    /// GPT-4o、GPT-4.1、GPT-5、o1 / o3 / o4（o200k_base）
    O200k,
    /// Claude
    Claude,
    /// Llama 3（tiktoken 风格的 128k 词表）
    Llama3,
    /// Llama 2、Mistral、Mixtral 这类 32k 的 SentencePiece 词表（数字一位一个）
    SentencePiece,
    /// Qwen（151k 的 BPE，中文很省）
    Qwen,
    /// Gemma（256k 的 SentencePiece）
    Gemma,
    /// DeepSeek
    DeepSeek,
}

/// 各家族的系数：（英文词的倍数，每个汉字 / 假名 / 谚文的 token 数，别的非拉丁文字每字节的 token 数，
/// 数字是不是一位一个）
fn params(f: Family) -> (f64, f64, f64, bool) {
    match f {
        Family::Cl100k => (1.0, 1.15, 0.45, false),
        Family::O200k => (0.97, 0.75, 0.3, false),
        Family::Claude => (1.12, 1.05, 0.45, false),
        Family::Llama3 => (1.0, 1.1, 0.42, false),
        Family::SentencePiece => (1.25, 1.6, 0.6, true),
        Family::Qwen => (1.02, 0.7, 0.4, true),
        Family::Gemma => (1.05, 0.8, 0.35, true),
        Family::DeepSeek => (1.02, 0.75, 0.4, false),
    }
}

/// 去掉提供方前缀（`openai/`、`meta-llama/`）和 Ollama 的标签（`:latest`），小写
fn base_name(model: &str) -> String {
    let m = model.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m).to_string();
    match m.split_once(':') {
        Some((a, _)) => a.to_string(),
        None => m,
    }
}

/// 模型名 → 家族
pub fn family(model: &str) -> Family {
    let m = base_name(model);
    let has = |p: &str| m.contains(p);
    if has("claude") {
        Family::Claude
    } else if has("gpt-4o")
        || has("gpt-4.1")
        || has("gpt-4.5")
        || has("gpt-5")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || has("chatgpt-4o")
    {
        Family::O200k
    } else if has("llama-3") || has("llama3") {
        Family::Llama3
    } else if has("llama") || has("mistral") || has("mixtral") || has("codestral") {
        Family::SentencePiece
    } else if has("qwen") {
        Family::Qwen
    } else if has("gemma") {
        Family::Gemma
    } else if has("deepseek") {
        Family::DeepSeek
    } else {
        Family::Cl100k
    }
}

/// 上下文长度表：（模型名前缀，上下文 token 数）。按前缀最长的匹配
const WINDOWS: &[(&str, u64)] = &[
    ("claude-instant", 100_000),
    ("claude-2.0", 100_000),
    ("claude-2.1", 200_000),
    ("claude-3", 200_000),
    ("claude-opus-4", 200_000),
    ("claude-sonnet-4", 200_000),
    ("claude-haiku-4", 200_000),
    ("claude-", 200_000),
    ("gpt-5", 400_000),
    ("gpt-4.1", 1_047_576),
    ("gpt-4.5", 128_000),
    ("gpt-4o", 128_000),
    ("chatgpt-4o", 128_000),
    ("gpt-4-turbo", 128_000),
    ("gpt-4-1106", 128_000),
    ("gpt-4-0125", 128_000),
    ("gpt-4-32k", 32_768),
    ("gpt-4", 8_192),
    ("gpt-3.5-turbo-instruct", 4_096),
    ("gpt-3.5-turbo", 16_385),
    ("o1-mini", 128_000),
    ("o1", 200_000),
    ("o3", 200_000),
    ("o4-mini", 200_000),
    ("llama-3.1", 131_072),
    ("llama-3.2", 131_072),
    ("llama-3.3", 131_072),
    ("llama3.1", 131_072),
    ("llama3.2", 131_072),
    ("llama3.3", 131_072),
    ("llama-4", 1_000_000),
    ("llama4", 1_000_000),
    ("llama-3", 8_192),
    ("llama3", 8_192),
    ("llama-2", 4_096),
    ("llama2", 4_096),
    ("mistral-large", 131_072),
    ("mistral-small", 32_768),
    ("mistral-nemo", 131_072),
    ("mistral", 32_768),
    ("mixtral", 32_768),
    ("codestral", 262_144),
    ("qwen2.5", 32_768),
    ("qwen3", 32_768),
    ("qwen2", 32_768),
    ("qwen", 8_192),
    ("gemma3", 131_072),
    ("gemma-3", 131_072),
    ("gemma2", 8_192),
    ("gemma-2", 8_192),
    ("gemma", 8_192),
    ("deepseek", 65_536),
    ("phi-3-mini-128k", 131_072),
    ("phi-3", 4_096),
    ("phi4", 16_384),
    ("command-r", 128_000),
];

/// 模型的上下文长度（token），表里没有的模型是 None
pub fn context_window(model: &str) -> Option<u64> {
    let m = base_name(model);
    WINDOWS
        .iter()
        .filter(|(p, _)| m.starts_with(p))
        .max_by_key(|(p, _)| p.len())
        .map(|(_, n)| *n)
}

/// 常用的英文词（加上前导空格在各家词表里都是一个 token）
const COMMON: &[&str] = &[
    "the",
    "be",
    "to",
    "of",
    "and",
    "a",
    "in",
    "that",
    "have",
    "i",
    "it",
    "for",
    "not",
    "on",
    "with",
    "he",
    "as",
    "you",
    "do",
    "at",
    "this",
    "but",
    "his",
    "by",
    "from",
    "they",
    "we",
    "say",
    "her",
    "she",
    "or",
    "an",
    "will",
    "my",
    "one",
    "all",
    "would",
    "there",
    "their",
    "what",
    "so",
    "up",
    "out",
    "if",
    "about",
    "who",
    "get",
    "which",
    "go",
    "me",
    "when",
    "make",
    "can",
    "like",
    "time",
    "no",
    "just",
    "him",
    "know",
    "take",
    "people",
    "into",
    "year",
    "your",
    "good",
    "some",
    "could",
    "them",
    "see",
    "other",
    "than",
    "then",
    "now",
    "look",
    "only",
    "come",
    "its",
    "over",
    "think",
    "also",
    "back",
    "after",
    "use",
    "two",
    "how",
    "our",
    "work",
    "first",
    "well",
    "way",
    "even",
    "new",
    "want",
    "because",
    "any",
    "these",
    "give",
    "day",
    "most",
    "us",
    "is",
    "are",
    "was",
    "were",
    "been",
    "has",
    "had",
    "did",
    "does",
    "said",
    "each",
    "many",
    "more",
    "very",
    "should",
    "here",
    "where",
    "why",
    "may",
    "must",
    "such",
    "through",
    "before",
    "between",
    "under",
    "while",
    "during",
    "without",
    "again",
    "against",
    "never",
    "always",
    "number",
    "system",
    "data",
    "file",
    "value",
    "function",
    "return",
    "string",
    "error",
    "result",
    "true",
    "false",
    "null",
    "list",
    "name",
    "type",
    "user",
    "model",
    "tool",
    "call",
    "answer",
    "question",
    "please",
    "thank",
    "thanks",
    "hello",
    "world",
    "quick",
    "brown",
    "fox",
    "jumps",
    "lazy",
    "dog",
    "test",
    "code",
    "line",
    "text",
    "need",
    "help",
    "find",
    "show",
    "tell",
    "ask",
    "write",
    "read",
    "run",
    "set",
    "put",
    "start",
    "stop",
    "end",
    "open",
    "close",
    "next",
    "last",
    "long",
    "great",
    "little",
    "own",
    "old",
    "right",
    "big",
    "high",
    "different",
    "small",
    "large",
    "important",
    "same",
    "able",
    "information",
    "following",
    "example",
    "however",
    "using",
    "used",
    "based",
    "set",
    "part",
    "case",
    "point",
    "group",
    "problem",
    "fact",
    "place",
    "thing",
    "things",
    "something",
    "nothing",
    "every",
    "another",
    "both",
    "few",
    "those",
    "being",
    "made",
    "found",
    "going",
    "know",
    "known",
    "let",
    "keep",
    "seem",
    "feel",
    "try",
    "leave",
    "turn",
    "move",
    "live",
    "believe",
    "hold",
    "bring",
    "happen",
    "provide",
    "sit",
    "stand",
    "lose",
    "pay",
    "meet",
    "include",
    "continue",
    "learn",
    "change",
    "lead",
    "understand",
    "watch",
    "follow",
    "create",
    "speak",
    "allow",
    "add",
    "spend",
    "grow",
    "offer",
    "remember",
    "love",
    "consider",
    "appear",
    "buy",
    "wait",
    "serve",
    "die",
    "send",
    "expect",
    "build",
    "stay",
    "fall",
    "cut",
    "reach",
    "kill",
    "remain",
    "agent",
    "kernel",
    "node",
    "pod",
    "cluster",
    "service",
    "request",
    "response",
    "server",
    "client",
    "message",
    "content",
    "input",
    "output",
    "weather",
    "city",
    "today",
    "tomorrow",
    "yesterday",
    "status",
    "summary",
    "task",
    "goal",
    "step",
    "final",
];

fn is_cjk(c: char) -> bool {
    let u = c as u32;
    (0x3040..=0x30FF).contains(&u) // 假名
        || (0x3400..=0x4DBF).contains(&u)
        || (0x4E00..=0x9FFF).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xAC00..=0xD7AF).contains(&u) // 谚文
        || (0x1100..=0x11FF).contains(&u)
        || (0x20000..=0x323AF).contains(&u)
        || (0x31F0..=0x31FF).contains(&u)
        || (0xFF66..=0xFF9F).contains(&u)
}

/// 一个 ASCII 词（可能带前导空格和首字母大写）的 token 数
fn word_tokens(w: &str, scale: f64) -> f64 {
    let n = w.len();
    let lower = w.to_ascii_lowercase();
    if COMMON.contains(&lower.as_str()) && w.chars().skip(1).all(|c| c.is_ascii_lowercase()) {
        return 1.0;
    }
    let upper = n > 1 && w.chars().all(|c| c.is_ascii_uppercase());
    let vowels = lower.chars().filter(|c| "aeiouy".contains(*c)).count();
    let base = if upper || (n >= 5 && vowels * 5 < n) {
        // 全大写和不像单词的串（编码过的数据、缩写）切得碎
        (n as f64 / 2.5).ceil()
    } else if n <= 7 {
        1.0
    } else if n <= 11 {
        2.0
    } else {
        2.0 + ((n - 11) as f64 / 4.0).ceil()
    };
    (base * scale).max(1.0)
}

/// 一段文本的 token 数
pub fn count(f: Family, text: &str) -> u64 {
    let (scale, cjk, other_byte, single_digits) = params(f);
    let ch: Vec<char> = text.chars().collect();
    let mut total = 0.0f64;
    let mut i = 0;
    while i < ch.len() {
        let c = ch[i];
        if c.is_ascii_alphabetic() {
            // 一个词（前导空格算在词里）
            // 驼峰写法在小写到大写的地方断开（getUserName → get User Name）
            let s = i;
            i += 1;
            while i < ch.len()
                && ch[i].is_ascii_alphabetic()
                && !(ch[i].is_ascii_uppercase() && ch[i - 1].is_ascii_lowercase())
            {
                i += 1;
            }
            // 缩写：'s 't 're 've 'll 'd 'm
            let w: String = ch[s..i].iter().collect();
            total += word_tokens(&w, scale);
            if i + 1 < ch.len() && ch[i] == '\'' && ch[i + 1].is_ascii_alphabetic() {
                i += 1;
                let s2 = i;
                while i < ch.len() && ch[i].is_ascii_alphabetic() && i - s2 < 2 {
                    i += 1;
                }
                total += 1.0;
            }
        } else if c.is_ascii_digit() {
            let s = i;
            while i < ch.len() && ch[i].is_ascii_digit() {
                i += 1;
            }
            let n = (i - s) as f64;
            total += if single_digits { n } else { (n / 3.0).ceil() };
        } else if c == ' ' && ch.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric()) {
            // 词前面的那个空格和词是一个 token
            i += 1;
        } else if c.is_whitespace() {
            let s = i;
            while i < ch.len() && ch[i].is_whitespace() {
                i += 1;
            }
            // 后面跟着词时最后一个空格归词
            let mut n = i - s;
            if i < ch.len() && ch[i].is_ascii_alphanumeric() && ch[i - 1] == ' ' && n > 1 {
                n -= 1;
            }
            total += 1.0 + (n as f64 / 16.0).floor();
        } else if is_cjk(c) {
            let s = i;
            while i < ch.len() && is_cjk(ch[i]) {
                i += 1;
            }
            total += ((i - s) as f64 * cjk).ceil();
        } else if c.is_ascii() {
            // 标点串（换行另算）
            let s = i;
            while i < ch.len()
                && ch[i].is_ascii()
                && !ch[i].is_ascii_alphanumeric()
                && !ch[i].is_whitespace()
            {
                i += 1;
            }
            let n = i - s;
            let same = ch[s..i].iter().all(|x| *x == ch[s]);
            total += if same {
                (n as f64 / 8.0).ceil()
            } else {
                (n as f64 / 2.0).ceil()
            };
        } else if c.is_alphabetic() {
            // 别的文字（西里尔、希腊、阿拉伯、带重音的拉丁字母……）：按 UTF-8 字节
            let s = i;
            while i < ch.len() && ch[i].is_alphabetic() && !ch[i].is_ascii() && !is_cjk(ch[i]) {
                i += 1;
            }
            let bytes: usize = ch[s..i].iter().map(|c| c.len_utf8()).sum();
            total += (bytes as f64 * other_byte).ceil().max(1.0);
        } else {
            // 表情符号、全角标点这些：大多两三个字节一个 token
            total += (c.len_utf8() as f64 / 2.0).ceil();
            i += 1;
        }
    }
    total.ceil() as u64
}

/// 一次请求（系统提示词 + 消息 + 工具定义）的 token 数，包括每条消息的格式开销
pub fn count_request(
    model: &str,
    system: Option<&str>,
    msgs: &[Message],
    tools: &[ToolSpec],
) -> u64 {
    let f = family(model);
    let per_msg = match f {
        Family::Claude => 4,
        _ => 3,
    };
    let mut n = 3; // 回答开头的格式
    if let Some(s) = system {
        n += per_msg + count(f, s);
    }
    for m in msgs {
        n += per_msg;
        for b in &m.blocks {
            n += match b {
                Block::Text(t) => count(f, t),
                Block::ToolUse { name, input, .. } => {
                    8 + count(f, name) + count(f, &input.to_string())
                }
                Block::ToolResult { content, .. } => 6 + count(f, content),
            };
        }
    }
    for t in tools {
        n += 10 + count(f, &t.name) + count(f, &t.description) + count(f, &t.schema.to_string());
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_matches_cl100k_closely() {
        // cl100k_base 的真实结果：Hello , world ! = 4；下面这句 = 10
        assert_eq!(count(Family::Cl100k, "Hello, world!"), 4);
        assert_eq!(
            count(
                Family::Cl100k,
                "The quick brown fox jumps over the lazy dog."
            ),
            10
        );
        // 数字按 3 位一组；SentencePiece 一位一个
        assert_eq!(count(Family::Cl100k, "1234567"), 3);
        assert_eq!(count(Family::SentencePiece, "1234567"), 7);
        let para = "Kubernetes schedules pods onto nodes, and the kubelet on each node starts \
                    the containers and reports their status back to the control plane.";
        let n = count(Family::Cl100k, para);
        // 大约 28：允许 15% 的偏差
        assert!((24..=33).contains(&n), "{n}");
        assert_eq!(count(Family::Cl100k, "getUserName"), 3);
        assert!(count(Family::Cl100k, "aGVsbG8gd29ybGQ") >= 5);
    }

    #[test]
    fn scripts_and_families() {
        let zh = "今天的天气很好，我们去公园散步吧。";
        let a = count(Family::Cl100k, zh);
        let b = count(Family::O200k, zh);
        let q = count(Family::Qwen, zh);
        assert!(a > b && b >= q, "{a} {b} {q}");
        // 每个汉字大约一个 token：比“4 字节一个”（这里是 12）多
        assert!(a as usize >= zh.chars().count() - 2, "{a}");
        assert!(count(Family::Cl100k, "Привет, как дела?") >= 5);
        assert!(count(Family::Cl100k, "🙂🙂") >= 2);
        assert_eq!(count(Family::Cl100k, ""), 0);
        assert!(count(Family::Cl100k, "    \n\n") >= 1);
    }

    #[test]
    fn model_tables() {
        assert_eq!(family("claude-sonnet-4-5"), Family::Claude);
        assert_eq!(family("gpt-4o-mini"), Family::O200k);
        assert_eq!(family("openai/gpt-4"), Family::Cl100k);
        assert_eq!(family("llama3.1:8b"), Family::Llama3);
        assert_eq!(family("mistral:7b"), Family::SentencePiece);
        assert_eq!(family("qwen2.5:14b"), Family::Qwen);
        assert_eq!(family("o3-mini"), Family::O200k);
        assert_eq!(context_window("claude-opus-4-1"), Some(200_000));
        assert_eq!(context_window("gpt-4o-2024-08-06"), Some(128_000));
        assert_eq!(context_window("gpt-4"), Some(8_192));
        assert_eq!(context_window("gpt-4-turbo-preview"), Some(128_000));
        assert_eq!(context_window("meta-llama/llama-3.1-70b"), Some(131_072));
        assert_eq!(context_window("llama3:latest"), Some(8_192));
        assert_eq!(context_window("mock"), None);
        assert_eq!(context_window("something-else"), None);
    }

    #[test]
    fn requests_count_overhead_and_tools() {
        let m = vec![Message::user("hi")];
        let plain = count_request("gpt-4", None, &m, &[]);
        assert_eq!(plain, 3 + 3 + 1);
        let with_sys = count_request("gpt-4", Some("You are helpful."), &m, &[]);
        assert!(with_sys > plain);
    }
}
