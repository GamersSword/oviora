//! HTTP subtitle translation engines (Google race, Bing fallback, MyMemory, DeepL, local LLM / Ollama),
//! ported from `src/platform/subtitle/SubtitleTranslator.cpp` (`Worker::translate*`, `postLocal`, `warm`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oviora_subtitle::{Glossary, ProtectedText, html_unescaped, restore_terms, strip_think, uni};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use url::Url;

const GOOGLE_PAGE_KEY: &str = "AIzaSyATBXajvzQLTDHEQbcpq0Ihe0vWDHmO520";
const BING_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Clone)]
pub struct TranslateParams {
    pub engine: i32, // 0 Google, 1 DeepL, 2 local, 3 MyMemory, 4 local + Google
    pub deepl_key: String,
    pub llm_url: String,
    pub llm_model: String,
    pub llm_key: String,
    pub source_lang: String,
    pub target_lang: String,
    pub glossary: Option<Arc<Glossary>>,
}

#[derive(Default, Clone)]
struct BingSession {
    ig: String,
    iid: String,
    key: String,
    token: String,
    cookies: String,
    until_ms: i64,
}

#[derive(Clone)]
pub struct TranslatorClient {
    http: Client,
    bing: Arc<Mutex<BingSession>>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_ollama_native(url: &str) -> bool {
    url.ends_with("/api/chat")
}

/// "localhost" first tries IPv6 ::1 which Ollama does not listen on (+2 s per request).
fn local_url(raw: &str) -> String {
    if let Ok(mut u) = Url::parse(raw) {
        if u.host_str() == Some("localhost") {
            let _ = u.set_host(Some("127.0.0.1"));
        }
        return u.into();
    }
    raw.to_string()
}

fn google_url(single: bool, text: &str, p: &TranslateParams, gtx: bool) -> Result<Url, String> {
    let base = if single {
        "https://translate.googleapis.com/translate_a/single"
    } else {
        "https://clients5.google.com/translate_a/t"
    };
    let mut u = Url::parse(base).map_err(|e| e.to_string())?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("client", if gtx { "gtx" } else { "dict-chrome-ex" });
        q.append_pair("sl", if p.source_lang.is_empty() { "auto" } else { &p.source_lang });
        q.append_pair("tl", &p.target_lang);
        if single {
            q.append_pair("dt", "t");
        }
        q.append_pair("q", text);
    }
    Ok(u)
}

fn protect(source: &str, p: &TranslateParams) -> (String, Option<ProtectedText>) {
    if let Some(g) = &p.glossary {
        let pt = g.protect(source, p.target_lang == "tr");
        let sent = uni::string(&pt.text);
        (sent, Some(pt))
    } else {
        (source.to_string(), None)
    }
}

fn restore(raw: &str, pt: &Option<ProtectedText>) -> String {
    match pt {
        Some(p) => restore_terms(raw, p),
        None => raw.to_string(),
    }
}

impl TranslatorClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { http, bing: Arc::new(Mutex::new(BingSession::default())) }
    }

    pub async fn warm(&self, p: &TranslateParams) {
        if (p.engine == 2 || p.engine == 4) && is_ollama_native(&p.llm_url) {
            if let Ok(mut u) = Url::parse(&local_url(&p.llm_url)) {
                u.set_path("/api/generate");
                let body = json!({ "model": p.llm_model, "keep_alive": "30m" });
                let _ = self
                    .http
                    .post(u)
                    .header("Content-Type", "application/json")
                    .timeout(Duration::from_secs(60))
                    .body(body.to_string())
                    .send()
                    .await;
            }
        }
    }

    pub async fn translate(&self, source: &str, p: &TranslateParams) -> Result<String, String> {
        let (sent, prot) = protect(source, p);
        match p.engine {
            1 => {
                let raw = self.translate_deepl(&sent, p).await?;
                let out = restore(raw.trim(), &prot);
                if out.is_empty() { Err("Çeviri cevabı boş geldi".into()) } else { Ok(out) }
            }
            2 => self.translate_race(source, &sent, &prot, p, false, true).await,
            4 => self.translate_race(source, &sent, &prot, p, true, true).await,
            3 => {
                let raw = self.translate_mymemory(&sent, p).await?;
                let out = restore(raw.trim(), &prot);
                if out.is_empty() { Err("Çeviri cevabı boş geldi".into()) } else { Ok(out) }
            }
            _ => self.translate_race(source, &sent, &prot, p, true, false).await,
        }
    }

    async fn translate_deepl(&self, sent: &str, p: &TranslateParams) -> Result<String, String> {
        let key = p.deepl_key.trim();
        if key.is_empty() {
            return Err("DeepL API anahtarı girilmemiş".into());
        }
        let url = if key.ends_with(":fx") {
            "https://api-free.deepl.com/v2/translate"
        } else {
            "https://api.deepl.com/v2/translate"
        };
        let mut body = serde_json::Map::new();
        body.insert("text".into(), json!([sent]));
        body.insert("target_lang".into(), json!(p.target_lang.to_uppercase()));
        if !p.source_lang.is_empty() {
            body.insert("source_lang".into(), json!(p.source_lang.to_uppercase()));
        }
        let resp = self
            .http
            .post(url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("DeepL-Auth-Key {key}"))
            .timeout(Duration::from_secs(8))
            .body(Value::Object(body).to_string())
            .send()
            .await
            .map_err(|e| format!("Çeviri hatası: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Çeviri hatası: HTTP {}", resp.status().as_u16()));
        }
        let raw = resp.bytes().await.map_err(|e| format!("Çeviri hatası: {e}"))?;
        let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("Çeviri hatası: {e}"))?;
        let text = doc
            .get("translations")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|o| o.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok(text)
    }

    async fn translate_mymemory(&self, sent: &str, p: &TranslateParams) -> Result<String, String> {
        let mut u = Url::parse("https://api.mymemory.translated.net/get").map_err(|e| e.to_string())?;
        let sl = if p.source_lang.is_empty() { "en" } else { &p.source_lang };
        u.query_pairs_mut()
            .append_pair("q", sent)
            .append_pair("langpair", &format!("{sl}|{}", p.target_lang));
        let resp = self
            .http
            .get(u)
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .map_err(|e| format!("Çeviri hatası: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Çeviri hatası: HTTP {}", resp.status().as_u16()));
        }
        let raw = resp.bytes().await.map_err(|e| format!("Çeviri hatası: {e}"))?;
        let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("Çeviri hatası: {e}"))?;
        Ok(doc
            .get("responseData")
            .and_then(|o| o.get("translatedText"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    async fn google_way(&self, way: u8, sent: &str, p: &TranslateParams) -> Result<String, String> {
        if way == 3 {
            let sl = if p.source_lang.is_empty() { "auto" } else { &p.source_lang };
            let body = json!([[[html_escape(sent)], sl, p.target_lang], "wt_lib"]);
            let resp = self
                .http
                .post("https://translate-pa.googleapis.com/v1/translateHtml")
                .header("Content-Type", "application/json+protobuf")
                .header("X-Goog-API-Key", GOOGLE_PAGE_KEY)
                .timeout(Duration::from_secs(8))
                .body(body.to_string())
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("HTTP {}", resp.status().as_u16()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let raw = doc
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("");
            return Ok(html_unescaped(raw));
        }

        let u = google_url(way != 1, sent, p, way == 2)?;
        let resp = self
            .http
            .get(u)
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if way != 1 {
            let mut out = String::new();
            if let Some(segs) = doc.as_array().and_then(|a| a.first()).and_then(Value::as_array) {
                for seg in segs {
                    if let Some(s) = seg.as_array().and_then(|a| a.first()).and_then(Value::as_str) {
                        out.push_str(s);
                    }
                }
            }
            Ok(out)
        } else {
            let first = doc.as_array().and_then(|a| a.first());
            let s = match first {
                Some(Value::String(s)) => s.as_str(),
                Some(Value::Array(a)) => a.first().and_then(Value::as_str).unwrap_or(""),
                _ => "",
            };
            Ok(s.to_string())
        }
    }

    async fn translate_local(&self, source: &str, p: &TranslateParams) -> Result<String, String> {
        let url = local_url(&p.llm_url);
        let native = is_ollama_native(&p.llm_url);
        let lang = if p.target_lang == "tr" { "Turkish" } else { &p.target_lang };
        let messages = if p.llm_model.contains("translategemma") {
            json!([{
                "role": "user",
                "content": format!(
                    "You are a professional English (en) to {lang} ({tl}) translator. Your goal is to accurately convey \
                     the meaning and nuances of the original English text while adhering to {lang} grammar, vocabulary, \
                     and cultural sensitivities.\nProduce only the {lang} translation, without any additional \
                     explanations or commentary. Please translate the following English text into {lang}:\n\n\n{source}",
                    tl = p.target_lang
                )
            }])
        } else {
            let hint = p
                .glossary
                .as_ref()
                .map(|g| g.hint(source, p.target_lang == "tr"))
                .unwrap_or_default();
            json!([
                {
                    "role": "system",
                    "content": format!(
                        "You translate video game subtitles into natural, fluent {lang}. Keep character names unchanged. \
                         Reply with only the translation, nothing else.{hint}"
                    )
                },
                { "role": "user", "content": source }
            ])
        };
        let mut body = serde_json::Map::new();
        body.insert("model".into(), json!(p.llm_model));
        body.insert("stream".into(), json!(false));
        body.insert("messages".into(), messages);
        if native {
            body.insert("keep_alive".into(), json!("30m"));
            body.insert("options".into(), json!({ "temperature": 0, "num_predict": 160 }));
        } else {
            body.insert("temperature".into(), json!(0));
        }

        let mut req = self
            .http
            .post(url)
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(20))
            .body(Value::Object(body).to_string());
        if !p.llm_key.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", p.llm_key));
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let raw = if native {
            doc.get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
        } else {
            doc.get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
        };
        Ok(strip_think(raw).trim().to_string())
    }

    async fn translate_bing(&self, sent: &str, p: &TranslateParams) -> Result<String, String> {
        let sess = {
            let g = self.bing.lock().unwrap_or_else(|e| e.into_inner());
            if !g.token.is_empty() && now_ms() < g.until_ms { Some(g.clone()) } else { None }
        };
        let sess = match sess {
            Some(s) => s,
            None => {
                let resp = self
                    .http
                    .get("https://www.bing.com/translator")
                    .header("User-Agent", BING_AGENT)
                    .timeout(Duration::from_secs(6))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                let cookies: Vec<String> = resp
                    .headers()
                    .get_all(reqwest::header::SET_COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .filter_map(|s| s.split(';').next())
                    .map(str::to_string)
                    .collect();
                let page = resp.text().await.map_err(|e| e.to_string())?;
                let parsed = parse_bing_session(&page, &cookies.join("; "))
                    .ok_or_else(|| "Bing oturumu bulunamadı".to_string())?;
                *self.bing.lock().unwrap_or_else(|e| e.into_inner()) = parsed.clone();
                parsed
            }
        };

        let mut u = Url::parse("https://www.bing.com/ttranslatev3").map_err(|e| e.to_string())?;
        u.query_pairs_mut()
            .append_pair("isVertical", "1")
            .append_pair("IG", &sess.ig)
            .append_pair("IID", &format!("{}.1", sess.iid));
        let from_lang = if p.source_lang.is_empty() { "auto-detect" } else { &p.source_lang };
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("fromLang", from_lang)
            .append_pair("to", &p.target_lang)
            .append_pair("text", sent)
            .append_pair("token", &sess.token)
            .append_pair("key", &sess.key)
            .finish()
            .replace('+', "%2B");

        let mut req = self
            .http
            .post(u)
            .header("User-Agent", BING_AGENT)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .timeout(Duration::from_secs(8))
            .body(form);
        if !sess.cookies.is_empty() {
            req = req.header("Cookie", sess.cookies);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap_or_default();
        let doc: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let text = doc
            .as_array()
            .and_then(|a| a.first())
            .and_then(|o| o.get("translations"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|o| o.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if text.is_empty() {
            self.bing.lock().unwrap_or_else(|e| e.into_inner()).token.clear();
            return Err(format!("empty answer (HTTP {status})"));
        }
        Ok(text)
    }

    /// Races Google endpoints (and local LLM when enabled); first usable answer wins and cancels losers.
    /// When all Google racers fail, falls back to Bing, then MyMemory.
    async fn translate_race(
        &self,
        source: &str,
        sent: &str,
        prot: &Option<ProtectedText>,
        p: &TranslateParams,
        google: bool,
        local: bool,
    ) -> Result<String, String> {
        let google_fails = std::env::var("OVIORA_TEST_GOOGLE_FAILS")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|v| v > 0);

        if google && google_fails && !local {
            return self.fallback_chain(sent, prot, p).await;
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<Result<String, String>>();
        let mut handles = Vec::new();
        let mut pending = 0usize;
        let mut escalated = false;

        let spawn_google = |way: u8,
                            handles: &mut Vec<tokio::task::JoinHandle<()>>,
                            pending: &mut usize| {
            let this = self.clone();
            let sent = sent.to_string();
            let prot = prot.clone();
            let p = p.clone();
            let tx = tx.clone();
            *pending += 1;
            handles.push(tokio::spawn(async move {
                let res = this.google_way(way, &sent, &p).await.and_then(|raw| {
                    let out = restore(raw.trim(), &prot);
                    if out.trim().is_empty() { Err("boş cevap".into()) } else { Ok(out.trim().to_string()) }
                });
                let _ = tx.send(res);
            }));
        };

        if google && !google_fails {
            spawn_google(3, &mut handles, &mut pending);
            spawn_google(1, &mut handles, &mut pending);
        }
        if local {
            let this = self.clone();
            let source = source.to_string();
            let p = p.clone();
            let tx = tx.clone();
            pending += 1;
            handles.push(tokio::spawn(async move {
                let res = this.translate_local(&source, &p).await.and_then(|out| {
                    if out.is_empty() { Err("boş cevap".into()) } else { Ok(out) }
                });
                let _ = tx.send(res);
            }));
        }

        let escalate_at = tokio::time::sleep(Duration::from_millis(300));
        tokio::pin!(escalate_at);
        let mut last_err = String::new();

        while pending > 0 {
            tokio::select! {
                _ = &mut escalate_at, if google && !google_fails && !escalated => {
                    escalated = true;
                    spawn_google(3, &mut handles, &mut pending);
                    spawn_google(2, &mut handles, &mut pending);
                }
                msg = rx.recv() => {
                    let Some(res) = msg else { break };
                    pending -= 1;
                    match res {
                        Ok(answer) => {
                            for h in handles {
                                h.abort();
                            }
                            return Ok(answer);
                        }
                        Err(e) => {
                            if !e.is_empty() {
                                last_err = e;
                            }
                            if google && !google_fails && !escalated {
                                escalated = true;
                                spawn_google(3, &mut handles, &mut pending);
                                spawn_google(2, &mut handles, &mut pending);
                            }
                        }
                    }
                }
            }
        }
        for h in handles {
            h.abort();
        }

        if google {
            self.fallback_chain(sent, prot, p).await
        } else {
            Err(format!("Yerel model cevap vermedi: {last_err}"))
        }
    }

    async fn fallback_chain(
        &self,
        sent: &str,
        prot: &Option<ProtectedText>,
        p: &TranslateParams,
    ) -> Result<String, String> {
        if let Ok(raw) = self.translate_bing(sent, p).await {
            let out = restore(raw.trim(), prot);
            if !out.is_empty() {
                return Ok(out);
            }
        }
        let raw = self.translate_mymemory(sent, p).await?;
        let out = restore(raw.trim(), prot);
        if out.is_empty() {
            Err("Çeviri cevabı boş geldi".into())
        } else {
            Ok(out)
        }
    }
}

fn parse_bing_session(page: &str, cookies: &str) -> Option<BingSession> {
    let ig = extract_between(page, "IG:\"", "\"")?;
    let iid = extract_between(page, "data-iid=\"", "\"").unwrap_or_else(|| "translator.5023".into());
    let marker = "params_AbusePreventionHelper";
    let pos = page.find(marker)?;
    let bracket = page[pos..].find('[')?;
    let rest = &page[pos + bracket + 1..];
    let end = rest.find(']')?;
    let parts: Vec<&str> = rest[..end].split(',').map(str::trim).collect();
    if parts.len() < 3 {
        return None;
    }
    let key = parts[0].to_string();
    let token = parts[1].trim_matches('"').to_string();
    let ttl_ms = parts[2].parse::<i64>().ok()?;
    if key.is_empty() || token.is_empty() {
        return None;
    }
    Some(BingSession {
        ig,
        iid,
        key,
        token,
        cookies: cookies.to_string(),
        until_ms: now_ms() + (ttl_ms - 120_000).max(60_000),
    })
}

fn extract_between(haystack: &str, start: &str, end: &str) -> Option<String> {
    let i = haystack.find(start)? + start.len();
    let j = haystack[i..].find(end)?;
    Some(haystack[i..i + j].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bing_session_parser_matches_page_shape() {
        let page = r#"var x = {IG:"ABCDEF1234",}; <div data-iid="translator.5028"> var params_AbusePreventionHelper = [1730000000000,"tok-xyz",3600000];"#;
        let s = parse_bing_session(page, "a=1").unwrap();
        assert_eq!(s.ig, "ABCDEF1234");
        assert_eq!(s.iid, "translator.5028");
        assert_eq!(s.key, "1730000000000");
        assert_eq!(s.token, "tok-xyz");
        assert_eq!(s.cookies, "a=1");
    }

    #[test]
    fn local_url_rewrites_localhost_to_ipv4() {
        assert_eq!(local_url("http://localhost:11434/api/chat"), "http://127.0.0.1:11434/api/chat");
        assert_eq!(local_url("http://127.0.0.1:11434/api/chat"), "http://127.0.0.1:11434/api/chat");
    }
}
