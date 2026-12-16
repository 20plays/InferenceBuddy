//! Model identity: what a machine offers, what a request needs, and whether they fit.
//!
//! Machines advertise [`ModelCard`]s instead of bare strings. A card carries the id the
//! runtime expects, the ids friends may ask for, and (when the runtime reports them) the
//! context window and capabilities. Everything unknown is permissive: a missing field
//! never rejects a request. Matching is exact id, then alias, then same family when the
//! requester allows substitution.

use crate::config::Substitution;
use crate::proto::{Info, ModelCard, Route};

/// A model name that asks the pool to choose, rather than naming one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Virtual {
    /// Any model that fits; the routing preference decides.
    Auto,
    /// Prefer measured speed.
    Fast,
    /// Prefer the largest / most capable model.
    Best,
    /// Prefer the cheapest machine.
    Cheap,
}

/// The virtual names every daemon offers at `/v1/models`.
pub const VIRTUALS: &[(&str, Virtual)] = &[
    ("pool/auto", Virtual::Auto),
    ("pool/fast", Virtual::Fast),
    ("pool/best", Virtual::Best),
    ("pool/cheap", Virtual::Cheap),
];

pub fn virtual_model(model: &str) -> Option<Virtual> {
    let m = model.trim();
    VIRTUALS
        .iter()
        .find(|(name, _)| m.eq_ignore_ascii_case(name))
        .map(|(_, v)| *v)
}

/// The prefix a person goes by in model names: "Sam K." becomes "sam-k".
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_alphanumeric() || c == '.' || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Give each person a distinct prefix: `people` are (person key, display name); the first
/// is reserved for yourself as "me". Two people with the same name get "-2", "-3" in a
/// stable order (by key), so a prefix doesn't change when someone else joins.
pub fn handles(me: &str, people: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = vec![("me".to_string(), me.to_string())];
    let mut sorted: Vec<&(String, String)> = people.iter().filter(|(k, _)| k != me).collect();
    sorted.sort();
    sorted.dedup_by(|a, b| a.0 == b.0);
    for (key, name) in sorted {
        let base = match slug(name) {
            b if b.is_empty() => "friend".to_string(),
            b => b,
        };
        let h = std::iter::once(base.clone())
            .chain((2..).map(|i| format!("{base}-{i}")))
            .find(|h| !out.iter().any(|(o, _)| o == h))
            .unwrap();
        out.push((h, key.clone()));
    }
    out
}

/// "sam/qwen4-35b" with a known prefix: the person's key and the model name without it.
/// A first part that isn't a known prefix (an id like "Qwen/Qwen3-35B") is left alone.
pub fn split_handle(model: &str, handles: &[(String, String)]) -> Option<(String, String)> {
    let (first, rest) = model.trim().split_once('/')?;
    let (_, key) = handles.iter().find(|(h, _)| h.eq_ignore_ascii_case(first))?;
    Some((key.clone(), rest.trim().to_string()))
}

/// What one request needs from a model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Needs {
    pub model: Option<String>,
    pub virtual_model: Option<Virtual>,
    /// Estimated prompt size in tokens (text and images, not raw base64 bytes).
    pub prompt_tokens: u32,
    pub max_output: Option<u32>,
    pub tools: bool,
    pub vision: bool,
}

impl Needs {
    /// Context this request may occupy, when known.
    pub fn context(&self) -> Option<u32> {
        let out = self.max_output.unwrap_or(0);
        (self.prompt_tokens > 0 || out > 0).then(|| self.prompt_tokens.saturating_add(out))
    }
}

/// "any", "auto" and "" mean whatever is available (the OpenAI-compatible convention).
pub fn is_auto(model: &str) -> bool {
    matches!(model.trim(), "" | "any" | "auto") || virtual_model(model).is_some()
}

/// The model a request asks for, including virtual names.
pub fn requested(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let m = v.get("model")?.as_str()?.trim();
    (!m.is_empty()).then(|| m.to_string())
}

/// Read the request once: model, size, tools and images.
pub fn needs(body: &[u8]) -> Needs {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Needs {
            prompt_tokens: (body.len() / 4) as u32,
            ..Default::default()
        };
    };
    let model = v
        .get("model")
        .and_then(|m| m.as_str())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(String::from);
    let mut chars = 0usize;
    let mut images = 0u32;
    if let Some(messages) = v.get("messages").and_then(|m| m.as_array()) {
        for m in messages {
            content_len(&m["content"], &mut chars, &mut images);
        }
    } else if let Some(p) = v.get("prompt").and_then(|p| p.as_str()) {
        chars += p.len();
    } else {
        chars += body.len();
    }
    // Tool definitions are prompt text too.
    if let Some(t) = v.get("tools").or_else(|| v.get("functions")) {
        chars += serde_json::to_string(t).map_or(0, |s| s.len());
    }
    let max_output = v
        .get("max_completion_tokens")
        .or_else(|| v.get("max_tokens"))
        .and_then(|n| n.as_u64())
        .map(|n| n.min(u32::MAX as u64) as u32);
    let tools = v
        .get("tools")
        .and_then(|t| t.as_array())
        .is_some_and(|t| !t.is_empty())
        || v.get("functions")
            .and_then(|t| t.as_array())
            .is_some_and(|t| !t.is_empty());
    let model = model;
    Needs {
        virtual_model: model.as_deref().and_then(virtual_model),
        model: model.filter(|m| !is_auto(m)),
        // ~4 characters per token, plus 8 for the chat framing; an image is ~1.2k tokens.
        prompt_tokens: (chars / 4) as u32 + images * 1200 + 8,
        max_output,
        tools,
        vision: images > 0,
    }
}

fn content_len(content: &serde_json::Value, chars: &mut usize, images: &mut u32) {
    match content {
        serde_json::Value::String(s) => *chars += s.len(),
        serde_json::Value::Array(parts) => {
            for p in parts {
                match p.get("type").and_then(|t| t.as_str()) {
                    Some("image_url" | "input_image" | "image") => *images += 1,
                    _ => content_len(&p["text"], chars, images),
                }
            }
        }
        serde_json::Value::Object(o) if o.contains_key("image_url") || o.get("type").is_some_and(|t| t == "image_url") => *images += 1,
        serde_json::Value::Object(o) => {
            for v in o.values() {
                content_len(v, chars, images);
            }
        }
        _ => {}
    }
}

/// Case and separator tolerant form of an id, for exact-ish comparison.
pub fn norm(id: &str) -> String {
    id.trim().to_lowercase().replace(['_', ' '], "-")
}

/// The family two ids share: the name and size, without quantisation or instruction tags.
/// "Qwen3-35B-A3B-Instruct-Q4_K_M" and "qwen3-35b-a3b" are the same family.
pub fn family(id: &str) -> String {
    let s = norm(id);
    let s = s.rsplit('/').next().unwrap_or(&s);
    let s = s.split(':').next().unwrap_or(s);
    let mut s = s.to_string();
    loop {
        let before = s.len();
        for suffix in [
            "-instruct",
            "-chat",
            "-it",
            "-base",
            "-gguf",
            ".gguf",
            "-awq",
            "-gptq",
            "-exl2",
            "-mlx",
            "-fp16",
            "-bf16",
            "-f16",
            "-int4",
            "-int8",
            "-q4-k-m",
            "-q4-0",
            "-q5-k-m",
            "-q5-0",
            "-q6-k",
            "-q8-0",
            "-q4",
            "-q5",
            "-q6",
            "-q8",
        ] {
            if let Some(t) = s.strip_suffix(suffix) {
                s = t.to_string();
            }
        }
        if s.len() == before {
            break;
        }
    }
    s.split('-')
        .filter(|p| !p.is_empty() && !is_quant(p))
        .collect::<Vec<_>>()
        .join("-")
}

/// The name that groups recipes and fine-tunes of one model: everything up to its size.
/// "Qwen4-35B-A3B-Uncensored-GSQ-RCO-IQ3_XXS" and "qwen4-35b-a3b-instruct-q4_k_m" are both
/// "qwen4-35b-a3b". An id without a size is its plain family.
pub fn group(id: &str) -> String {
    let fam = family(id);
    let parts: Vec<&str> = fam.split('-').collect();
    let is_size = |p: &str| {
        let t = p.strip_prefix('a').or_else(|| p.strip_prefix('e')).unwrap_or(p);
        t.strip_suffix('b').is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
    };
    match parts.iter().rposition(|p| is_size(p)) {
        // The first part is the name: a size there ("7b-chat") isn't a group end.
        Some(i) if i > 0 => parts[..=i].join("-"),
        _ => fam,
    }
}

fn is_quant(p: &str) -> bool {
    let p = p.trim();
    if p.is_empty() {
        return false;
    }
    let numeric = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let body = p.strip_prefix('q').or_else(|| p.strip_prefix("iq"));
    if let Some(b) = body {
        let b = b.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        if let Some((n, rest)) = b.split_once(|c: char| !c.is_ascii_digit()) {
            if numeric(n)
                && rest
                    .chars()
                    .all(|c| matches!(c, 'k' | 'm' | 's' | '_' | '-'))
            {
                return true;
            }
        } else if numeric(b) {
            return true;
        }
    }
    matches!(
        p,
        "fp16"
            | "bf16"
            | "f16"
            | "f32"
            | "awq"
            | "gptq"
            | "exl2"
            | "mlx"
            | "gguf"
            | "int4"
            | "int8"
    ) || (p.starts_with("fp") && numeric(&p[2..]))
}

/// Parameter count named in the id ("35b", "1.5b"), for "pool/best".
pub fn params_b(id: &str) -> Option<f32> {
    let s = norm(id);
    for part in s.split(['-', '_', '/', ':']) {
        if let Some(n) = part.strip_suffix('b')
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit() || c == '.')
            && let Ok(v) = n.parse::<f32>()
            && v > 0.0
        {
            return Some(v);
        }
    }
    None
}

fn quant(id: &str) -> Option<String> {
    let s = norm(id);
    s.split(['-', '_'])
        .find(|p| is_quant(p))
        .map(str::to_string)
}

/// How well a card answers the wanted name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum How {
    Exact,
    Alias,
    Family,
    /// The requester allowed any model ("allow_substitution = any").
    Any,
}

/// Match one card against a wanted model name.
pub fn matches(card: &ModelCard, want: &str, sub: Substitution) -> Option<How> {
    let w = norm(want);
    if norm(&card.id) == w {
        return Some(How::Exact);
    }
    if card.aliases.iter().any(|a| norm(a) == w) {
        return Some(How::Alias);
    }
    // The same family, or the same group ("qwen4-35b-a3b" for any recipe of it).
    if (!card.family.is_empty() && card.family == family(want)) || group(&card.id) == group(want) {
        return Some(match sub {
            Substitution::Off => return None,
            _ => How::Family,
        });
    }
    (sub == Substitution::Any && !card.id.is_empty()).then_some(How::Any)
}

/// Could a card take this request's size? Unknown context is always allowed.
pub fn fits(card: &ModelCard, needs: &Needs) -> bool {
    match (card.context, needs.context()) {
        (Some(ctx), Some(want)) => want <= ctx,
        _ => true,
    }
    // A card that cannot do vision is never confidently excluded: old peers send no
    // capability flags at all, so a missing flag means "unknown", not "no".
}

/// Choose a card for this request: best match kind, then smallest context that fits.
/// Returns the canonical id to send and how it matched.
pub fn pick(cards: &[ModelCard], needs: &Needs, sub: Substitution) -> Option<(String, How)> {
    if cards.is_empty() {
        return None;
    }
    if let Some(want) = &needs.model {
        let mut best: Option<(&ModelCard, How)> = None;
        for card in cards.iter().filter(|c| fits(c, needs)) {
            let Some(how) = matches(card, want, sub) else {
                continue;
            };
            if best.is_none_or(|(b, bh)| {
                (how, b.context.unwrap_or(u32::MAX)) < (bh, card.context.unwrap_or(u32::MAX))
            }) {
                best = Some((card, how));
            }
        }
        if let Some((card, how)) = best {
            return Some((card.id.clone(), how));
        }
        // Exact ids are preferred, but a client that asked for a name no card knows may
        // still be served by "any" when it explicitly allowed that.
        return (sub == Substitution::Any)
            .then(|| (cards[0].id.clone(), How::Any))
            .filter(|_| fits(&cards[0], needs));
    }
    // Auto or a virtual model: pick the most capable card for pool/best, else the first
    // that fits.
    let mut usable: Vec<&ModelCard> = cards.iter().filter(|c| fits(c, needs)).collect();
    if usable.is_empty() {
        return None;
    }
    if needs.virtual_model == Some(Virtual::Best) {
        usable.sort_by(|a, b| {
            b.params_b
                .unwrap_or(0.0)
                .total_cmp(&a.params_b.unwrap_or(0.0))
        });
    }
    usable.first().map(|c| (c.id.clone(), How::Any))
}

/// Build cards from the ids a runtime lists plus the owner's aliases.
pub fn cards_from(models: &[String], aliases: &[String], context: Option<u32>) -> Vec<ModelCard> {
    let mut cards: Vec<ModelCard> = models
        .iter()
        .filter(|m| !m.trim().is_empty())
        .map(|id| ModelCard {
            id: id.trim().to_string(),
            aliases: Vec::new(),
            family: family(id),
            context,
            max_output: None,
            vision: false,
            tools: false,
            params_b: params_b(id),
            quant: quant(id),
        })
        .collect();
    if cards.is_empty() {
        // Nothing loaded yet and no remembered ids: aliases are all we know.
        for a in aliases.iter().filter(|a| !a.trim().is_empty()) {
            cards.push(ModelCard {
                id: a.trim().to_string(),
                family: family(a),
                context,
                params_b: params_b(a),
                quant: quant(a),
                ..Default::default()
            });
        }
        return cards;
    }
    for a in aliases.iter().filter(|a| !a.trim().is_empty()) {
        let f = family(a);
        let i = cards.iter().position(|c| c.family == f).unwrap_or(0);
        if norm(&cards[i].id) != norm(a) && cards[i].aliases.iter().all(|x| norm(x) != norm(a)) {
            cards[i].aliases.push(a.trim().to_string());
        }
    }
    cards
}

/// A friend's route card, from the fast route push or from the last full Info.
pub fn route_of(info: &Info) -> Route {
    if let Some(r) = &info.route
        && (!r.models.is_empty() || r.updated > 0)
    {
        return r.clone();
    }
    Route {
        available: info.available,
        loaded: info.loaded,
        on_demand: info.on_demand,
        models: if info.model_cards.is_empty() {
            cards_from(&info.models, &[], None)
        } else {
            info.model_cards.clone()
        },
        inflight: info.inflight,
        queue: info.queue,
        max_concurrent: info.max_concurrent,
        session_max_s: info.session_max_s,
        keep_serving_s: info.keep_serving_s,
        mode: info.mode.clone(),
        price_per_kwh: info.price_per_kwh,
        load_secs: info.load_secs,
        updated: 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn handles_are_distinct_and_stable() {
        let people = vec![
            ("b".to_string(), "Sam K.".to_string()),
            ("a".to_string(), "Sam K.".to_string()),
            ("c".to_string(), "me".to_string()),
        ];
        let hs = super::handles("mine", &people);
        let of = |k: &str| hs.iter().find(|(_, key)| key == k).unwrap().0.clone();
        assert_eq!(of("mine"), "me");
        assert_eq!(of("a"), "sam-k.");
        assert_eq!(of("b"), "sam-k.-2");
        assert_eq!(of("c"), "me-2");
        assert_eq!(super::split_handle("Sam-K./qwen", &hs), Some(("a".into(), "qwen".into())));
        assert_eq!(super::split_handle("Qwen/Qwen3-35B", &hs), None);
    }

    #[test]
    fn recipes_of_one_model_share_a_group() {
        assert_eq!(super::group("Qwen4-35B-A3B-Uncensored-GSQ-RCO-IQ3_XXS"), "qwen4-35b-a3b");
        assert_eq!(super::group("qwen4-35b-a3b-instruct-Q4_K_M"), "qwen4-35b-a3b");
        assert_eq!(super::group("llama-3.1-8b-instruct"), "llama-3.1-8b");
        assert_eq!(super::group("gemma"), "gemma");
    }

    use super::*;

    #[test]
    fn families_ignore_quant_and_tags() {
        assert_eq!(family("Qwen3-35B-A3B-Instruct-Q4_K_M"), "qwen3-35b-a3b");
        assert_eq!(family("qwen3-35b-a3b"), "qwen3-35b-a3b");
        assert_eq!(
            family("meta-llama/Llama-3.1-8B-Instruct-GGUF"),
            "llama-3.1-8b"
        );
        assert_eq!(family("gemma-3-27b-it"), "gemma-3-27b");
    }

    #[test]
    fn params_and_quant() {
        assert_eq!(params_b("qwen3-35b-a3b"), Some(35.0));
        assert_eq!(params_b("llama-3.1-8b-instruct"), Some(8.0));
        assert_eq!(params_b("qwen2.5-1.5b"), Some(1.5));
        assert_eq!(quant("qwen3-35b-q4_k_m"), Some("q4".into()));
        assert_eq!(quant("llama-3.1-8b-instruct"), None);
    }

    #[test]
    fn matching_is_exact_then_alias_then_family() {
        let cards = cards_from(
            &["qwen3-35b-a3b-q4_k_m".into()],
            &["qwen4-35b".into()],
            Some(65536),
        );
        assert_eq!(
            matches(&cards[0], "qwen3-35b-a3b-q4_k_m", Substitution::Off),
            Some(How::Exact)
        );
        assert_eq!(
            matches(&cards[0], "QWEN4-35B", Substitution::Off),
            Some(How::Alias)
        );
        assert_eq!(matches(&cards[0], "qwen3-35b-a3b", Substitution::Off), None);
        assert_eq!(
            matches(&cards[0], "qwen3-35b-a3b", Substitution::Family),
            Some(How::Family)
        );
    }

    #[test]
    fn context_and_vision_do_not_exclude_unknown() {
        let mut card = cards_from(&["m".into()], &[], Some(8192)).remove(0);
        assert!(fits(
            &card,
            &Needs {
                prompt_tokens: 8000,
                max_output: Some(100),
                ..Default::default()
            }
        ));
        assert!(!fits(
            &card,
            &Needs {
                prompt_tokens: 8000,
                max_output: Some(1000),
                ..Default::default()
            }
        ));
        card.context = None;
        assert!(fits(
            &card,
            &Needs {
                prompt_tokens: 100_000,
                ..Default::default()
            }
        ));
    }

    #[test]
    fn needs_reads_tools_and_images() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image_url","image_url":{"url":"data:..."}}]}],"tools":[{"type":"function"}]}"#;
        let n = needs(body);
        assert!(n.tools);
        assert!(n.vision);
        assert!(n.prompt_tokens >= 1200);
    }

    #[test]
    fn virtual_names_are_auto() {
        assert_eq!(virtual_model("pool/fast"), Some(Virtual::Fast));
        assert!(is_auto("any"));
        assert!(is_auto("pool/auto"));
        assert!(!is_auto("qwen3"));
    }
}
