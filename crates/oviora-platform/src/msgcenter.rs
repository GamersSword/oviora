//! The networked half of `MessageCenter` on top of [`crate::messaging`]: the device key (made once,
//! DPAPI-kept in `platform.ini` `[mesaj]`), `e2e_key_put`, `msg_fetch` → `e2e_keys` → decrypt, `msg_send`
//! (direct and group, with the group retry), `msg_read`, and `mesajlar.dat`.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use zeroize::Zeroizing;

use crate::messaging::{IncomingEnvelope, SenderIdentity, build_direct_send_request, build_group_send_request, conv_key, prepare_outgoing_text};
use crate::server::group_send_should_retry;
use crate::service::{ChatMessage, Core, PlatformEvent, now_ms, obj, random_hex16};
use crate::util::to_base64;

impl Core {
    fn me_lower(&self) -> String {
        self.lock().user.to_lowercase()
    }

    /// `ensureKey`: the stored device key, else a new one (written at once).
    fn ensure_key(&self) -> bool {
        if self.lock().msg.priv_key.is_some() {
            return true;
        }
        let (device, key) = match self.store.load_device_key() {
            Some(k) => k,
            None => {
                let Ok((key, _)) = oviora_crypto::keygen() else { return false };
                let device = random_hex16();
                if self.store.save_device_key(&device, &key).is_err() {
                    return false;
                }
                (device, key)
            }
        };
        let pub_key = oviora_crypto::public_key(&key);
        let mut s = self.lock();
        s.msg.device_id = device;
        s.msg.pub_key = pub_key;
        s.msg.priv_key = Some(key);
        true
    }

    /// `onLogin` for messages: key, history of this account, key on the server.
    pub(crate) async fn messages_on_login(self: Arc<Self>) {
        if !self.ensure_key() {
            return;
        }
        let me = self.me_lower();
        let load = self.lock().msg.loaded_for != me;
        if load {
            if let Some(plain) = self.store.load_messages() {
                let mut s = self.lock();
                let crate::service::MsgCenter { state, keys, .. } = &mut s.msg;
                state.load_local_store(&plain, &me, keys);
            }
            self.lock().msg.loaded_for = me;
            self.emit(PlatformEvent::ChatChanged);
        }
        self.publish_key().await;
    }

    async fn publish_key(self: &Arc<Self>) -> bool {
        let (device, pub_b64) = {
            let mut s = self.lock();
            if s.msg.priv_key.is_none() || s.msg.publishing || !s.signed_in {
                return s.msg.key_published;
            }
            s.msg.publishing = true;
            (s.msg.device_id.clone(), to_base64(&s.msg.pub_key))
        };
        let auth = self.auth_gen_now();
        let reply = self.post("e2e_key_put", obj(&[("device", json!(device)), ("pub", json!(pub_b64))])).await;
        if auth != self.auth_gen_now() {
            return false;
        }
        let ok = reply.error.is_none();
        {
            let mut s = self.lock();
            s.msg.publishing = false;
            s.msg.key_published |= ok;
        }
        if ok {
            self.emit(PlatformEvent::MessagingReady(true));
        }
        ok
    }

    /// `loadKeys`: device keys of `users` (TOFU-checked).
    async fn load_keys(self: &Arc<Self>, users: &[String]) -> bool {
        let list: Vec<Value> = users.iter().map(|u| json!(u)).collect();
        let auth = self.auth_gen_now();
        let reply = self.post("e2e_keys", obj(&[("users", Value::Array(list))])).await;
        if auth != self.auth_gen_now() || reply.error.is_some() {
            return false;
        }
        let me = self.me_lower();
        let res = self.lock().msg.keys.ingest_e2e_keys(&reply.value(), &me);
        if res.trusted_changed {
            self.save_messages();
        }
        true
    }

    pub(crate) fn save_messages(&self) {
        let json = {
            let s = self.lock();
            let me = s.user.to_lowercase();
            s.msg.state.serialize_local_store(&me, &s.msg.keys)
        };
        if let Some(json) = json {
            let json = Zeroizing::new(json);
            let _ = self.store.save_messages(&json);
        }
    }

    pub(crate) async fn messages_loop(self: Arc<Self>) {
        loop {
            let wait = {
                let s = self.lock();
                if s.msg.open_with.is_empty() && s.msg.open_group == 0 {
                    self.cfg.timing.messages
                } else {
                    self.cfg.timing.messages_open
                }
            };
            tokio::time::sleep(wait).await;
            if self.signed_in() && self.lock().msg.priv_key.is_some() {
                self.fetch_messages().await;
            }
            if self.lock().msg.state.expire_typing(now_ms()) {
                self.emit(PlatformEvent::TypingChanged);
            }
        }
    }

    /// `fetch`.
    pub(crate) async fn fetch_messages(self: &Arc<Self>) {
        if !self.signed_in() || self.lock().msg.priv_key.is_none() {
            return;
        }
        if !self.lock().msg.key_published {
            // Nothing can come until the key is on the server (failed before: offline at the start)
            if !self.publish_key().await {
                return;
            }
        }
        let (device, since, reads_since) = {
            let mut s = self.lock();
            if s.msg.fetching {
                return;
            }
            s.msg.fetching = true;
            (s.msg.device_id.clone(), s.msg.state.last_id, s.msg.state.reads_last)
        };
        self.fetch_round(device, since, reads_since).await;
        self.lock().msg.fetching = false;
    }

    async fn fetch_round(self: &Arc<Self>, device: String, since: i64, reads_since: i64) {
        let auth = self.auth_gen_now();
        let reply = self
            .post(
                "msg_fetch",
                obj(&[("device", json!(device)), ("since", json!(since as f64)), ("reads_since", json!(reads_since as f64))]),
            )
            .await;
        if auth != self.auth_gen_now() || reply.error.is_some() {
            return;
        }
        let r = reply.value();
        let me = self.me_lower();
        let state_res = {
            let mut s = self.lock();
            let open = s.msg.open_key();
            let res = s.msg.state.apply_fetch_state(&r, &me, now_ms());
            if res.reads_changed {
                s.msg.state.recompute_unread(&open);
            }
            res
        };
        if state_res.reads_changed {
            self.save_messages();
            self.emit(PlatformEvent::ChatChanged);
        }
        if state_res.typing_changed {
            self.emit(PlatformEvent::TypingChanged);
        }
        let list: Vec<IncomingEnvelope> = r
            .get("messages")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(IncomingEnvelope::from_json).collect())
            .unwrap_or_default();
        if list.is_empty() {
            return;
        }
        let mut need: Vec<String> = Vec::new();
        for e in &list {
            let from = e.from.to_lowercase();
            if !need.contains(&from) {
                need.push(from);
            }
        }
        // A group I was just added to: the groups once more first; only a view that really came counts
        let unknown_group = {
            let s = self.lock();
            list.iter().any(|e| e.group != 0 && !known_group(&s, e.group))
        };
        if unknown_group {
            let seen = self.lock().msg.groups_seen;
            self.refresh_groups().await;
            if auth != self.auth_gen_now() || self.lock().msg.groups_seen == seen {
                return;
            }
        }
        // Without the senders' keys every copy would be kept unreadable for good: wait for the next round
        if !self.load_keys(&need).await || auth != self.auth_gen_now() {
            return;
        }
        let foreground = self.lock().foreground;
        let (res, read_req, group_names) = {
            let mut s = self.lock();
            let known: Option<HashSet<i32>> = s.groups.as_ref().map(|g| g.groups.iter().map(|x| x.id).collect());
            let open = s.msg.open_key();
            let open_group = s.msg.open_group;
            let open_with = s.msg.open_with.clone();
            let crate::service::MsgCenter { state, keys, priv_key, .. } = &mut s.msg;
            let Some(priv_key) = priv_key.as_ref() else { return };
            let res = state.apply_fetched_messages(&list, priv_key, &me, keys, &open, known.as_ref());
            let mut read_req = None;
            if res.messages_changed {
                read_req = state.mark_open_read(open_group, &open_with, foreground).1;
                state.recompute_unread(&open);
            }
            let names: Vec<String> = res
                .notifications
                .iter()
                .map(|n| {
                    s.groups
                        .as_ref()
                        .and_then(|g| g.groups.iter().find(|x| x.id == n.group))
                        .map(|g| g.name.clone())
                        .unwrap_or_default()
                })
                .collect();
            (res, read_req, names)
        };
        if res.messages_changed || res.last_id_changed {
            self.save_messages();
        }
        if res.typing_changed {
            self.emit(PlatformEvent::TypingChanged);
        }
        if res.messages_changed {
            self.emit(PlatformEvent::ChatChanged);
        }
        for (n, group_name) in res.notifications.into_iter().zip(group_names) {
            self.emit(PlatformEvent::IncomingMessage {
                from: n.from,
                preview: n.preview,
                group: n.group,
                group_name,
            });
        }
        if let Some(req) = read_req {
            self.send_read(req).await;
        }
    }

    async fn send_read(self: &Arc<Self>, req: crate::messaging::MsgReadRequest) {
        if let Ok(Value::Object(body)) = serde_json::to_value(&req) {
            let _ = self.post("msg_read", body).await;
        }
    }

    /// `openChat` / `openGroupChat` (both empty: closed).
    pub(crate) fn open_chat(self: &Arc<Self>, peer: &str, group: i32) {
        let foreground = self.lock().foreground;
        let read_req = {
            let mut s = self.lock();
            s.msg.open_with = if group != 0 { String::new() } else { peer.to_string() };
            s.msg.open_group = group;
            let open = s.msg.open_key();
            let open_with = s.msg.open_with.clone();
            let req = s.msg.state.mark_open_read(group, &open_with, foreground).1;
            s.msg.state.recompute_unread(&open);
            req
        };
        self.emit(PlatformEvent::ChatChanged);
        self.emit(PlatformEvent::TypingChanged);
        if peer.is_empty() && group == 0 {
            return;
        }
        let me = self.clone();
        let peer = peer.to_string();
        self.rt.spawn(async move {
            if let Some(req) = read_req {
                me.send_read(req).await;
            }
            if me.signed_in() {
                let mut users = if group != 0 { me.group_members(group) } else { vec![peer] };
                users.push(me.me_lower());
                me.load_keys(&users).await;
                me.fetch_messages().await;
            }
        });
    }

    /// `groupMembers`: the other members of a group.
    pub(crate) fn group_members(&self, group: i32) -> Vec<String> {
        let s = self.lock();
        let me = s.user.to_lowercase();
        s.groups
            .as_ref()
            .and_then(|g| g.groups.iter().find(|x| x.id == group))
            .map(|g| {
                g.members
                    .iter()
                    .filter(|m| !m.me && m.name.to_lowercase() != me)
                    .map(|m| m.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn conversation(&self, peer: &str, group: i32) -> Vec<ChatMessage> {
        let s = self.lock();
        let key = conv_key(group, peer);
        let members = if group != 0 {
            s.groups
                .as_ref()
                .and_then(|g| g.groups.iter().find(|x| x.id == group))
                .map(|g| g.members.iter().filter(|m| !m.me).count())
                .unwrap_or(0)
        } else {
            0
        };
        s.msg
            .state
            .messages
            .iter()
            .filter(|m| conv_key(m.group, &m.peer) == key)
            .map(|m| ChatMessage {
                status: s.msg.state.delivery_status(m, members),
                message: m.clone(),
            })
            .collect()
    }

    fn mark_sent(&self, mid: &str, reply: Option<&Map<String, Value>>) {
        let mut s = self.lock();
        if let Some(m) = s.msg.state.messages.iter_mut().find(|m| m.mid == mid) {
            match reply {
                Some(r) => {
                    m.id = r.get("id").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                    m.sat = r.get("at").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                    m.failed = false;
                }
                None => m.failed = true,
            }
        }
    }

    /// `send` + `sendDirect` / `sendGroup`.
    pub(crate) async fn send_message(self: &Arc<Self>, to: &str, group: i32, text_in: &str) -> Result<(), String> {
        let text = prepare_outgoing_text(text_in);
        if text.is_empty() || (to.is_empty() && group == 0) || !self.signed_in() || self.lock().msg.priv_key.is_none() {
            return Err("cannot send".into());
        }
        let mid = random_hex16();
        let at = now_ms();
        {
            let mut s = self.lock();
            let user = s.user.clone();
            s.msg.state.messages.push(crate::messaging::Message {
                id: 0,
                mid: mid.clone(),
                peer: if group != 0 { user } else { to.to_string() },
                group,
                mine: true,
                text: text.clone(),
                at,
                sat: 0,
                failed: false,
            });
        }
        self.emit(PlatformEvent::ChatChanged);
        let result = if group != 0 {
            self.send_group_now(group, &mid, &text, at).await
        } else {
            self.send_direct_now(to, &mid, &text, at).await
        };
        match &result {
            Ok(r) => self.mark_sent(&mid, Some(r)),
            Err(e) => {
                self.mark_sent(&mid, None);
                self.emit(PlatformEvent::MessageFailed(e.clone()));
            }
        }
        self.save_messages();
        self.emit(PlatformEvent::ChatChanged);
        result.map(|_| ())
    }

    async fn send_direct_now(self: &Arc<Self>, to: &str, mid: &str, text: &str, at: i64) -> Result<Map<String, Value>, String> {
        let me = self.me_lower();
        // Fresh keys for both sides right before encrypting (new devices, changed keys)
        self.load_keys(&[to.to_string(), me.clone()]).await;
        let req = {
            let s = self.lock();
            let priv_key = s.msg.priv_key.as_ref().ok_or("no key")?;
            let sender = SenderIdentity {
                priv_key,
                user: &me,
                device_id: &s.msg.device_id,
            };
            build_direct_send_request(sender, to, mid, text, at, &s.msg.keys)?
        };
        let Ok(Value::Object(body)) = serde_json::to_value(&req) else {
            return Err("encode".into());
        };
        let reply = self.post("msg_send", body).await;
        match reply.error {
            Some(e) => Err(e),
            None => Ok(reply.json),
        }
    }

    async fn send_group_now(self: &Arc<Self>, group: i32, mid: &str, text: &str, at: i64) -> Result<Map<String, Value>, String> {
        let me = self.me_lower();
        let mut retried = false;
        loop {
            self.refresh_groups().await;
            let members = self.group_members(group);
            let mut users = members.clone();
            users.push(me.clone());
            if !members.is_empty() {
                self.load_keys(&users).await;
            }
            let req = {
                let s = self.lock();
                let priv_key = s.msg.priv_key.as_ref().ok_or("no key")?;
                let sender = SenderIdentity {
                    priv_key,
                    user: &me,
                    device_id: &s.msg.device_id,
                };
                build_group_send_request(sender, group, &members, mid, text, at, &s.msg.keys)?
            };
            let Ok(Value::Object(body)) = serde_json::to_value(&req) else {
                return Err("encode".into());
            };
            let reply = self.post("msg_send", body).await;
            let Some(error) = reply.error else { return Ok(reply.json) };
            // Someone left meanwhile or a member's devices changed: once more with the same id
            if group_send_should_retry(&reply.json, retried) {
                retried = true;
                continue;
            }
            return Err(error);
        }
    }
}

fn known_group(s: &crate::service::State, group: i32) -> bool {
    s.groups.as_ref().is_some_and(|g| g.groups.iter().any(|x| x.id == group))
}
