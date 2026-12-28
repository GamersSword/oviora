//! Network-free E2E messaging logic of `MessageCenter` (`src/platform/MessageCenter.cpp`):
//! message envelopes, AAD construction, device key management & TOFU trust tracking, safety codes,
//! encryption/decryption (delegating crypto to `oviora-crypto`), read/delivery/typing state,
//! and local history (`mesajlar.dat`) JSON serialization (without DPAPI).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::util::{
    from_base64, to_base64, truncate_utf16_no_split, val_bool, val_i32, val_i64, val_str,
};

pub const KEEP_PER_FRIEND: usize = 500;
pub const MAX_TEXT: usize = 2000;
pub const MAX_GROUP_MEMBER_DEVICES: usize = 8;
pub const TYPING_TTL_MS: i64 = 7_000;
pub const TYPING_MIN_INTERVAL_MS: i64 = 3_500;
pub const TYPING_STOP_WINDOW_MS: i64 = 6_000;
pub const UNDECRYPTABLE_TEXT: &str =
    "[Bu mesaj açılamadı: gönderenin anahtarı değişmiş olabilir]";

/// A single device's X25519 public key (`MessageCenter::DeviceKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceKey {
    pub device: String,
    pub pub_key: oviora_crypto::PublicKey,
}

/// A message in local history (`MessageCenter::Message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub mid: String,
    pub peer: String,
    pub group: i32,
    pub mine: bool,
    pub text: String,
    pub at: i64,
    pub sat: i64,
    pub failed: bool,
}

/// Outgoing message delivery / read state matching `MessageCenter::chat()` (`MessageCenter.cpp:936-950`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeliveryStatus {
    Failed,
    Sending,
    Sent,
    Read,
    SeenBy { seen: usize, total: usize },
}

/// One encrypted per-device copy inside `msg_send`'s `"items"` / `"self_items"` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedItem {
    pub device: String,
    pub eph: String,
    pub nonce: String,
    pub ct: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// Request body for `e2e_key_put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eKeyPutRequest {
    pub device: String,
    #[serde(rename = "pub")]
    pub pub_key: String,
}

/// Request body for `e2e_keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct E2eKeysRequest {
    pub users: Vec<String>,
}

/// Request body for direct `msg_send` (`MessageCenter.cpp:416-417`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgSendDirectRequest {
    pub to: String,
    pub mid: String,
    pub from_device: String,
    pub items: Vec<EncryptedItem>,
    pub self_items: Vec<EncryptedItem>,
}

/// Request body for group `msg_send` (`MessageCenter.cpp:488-489`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgSendGroupRequest {
    pub group: i32,
    pub mid: String,
    pub from_device: String,
    pub items: Vec<EncryptedItem>,
    pub self_items: Vec<EncryptedItem>,
}

/// Request body for `msg_fetch` (`MessageCenter.cpp:689`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgFetchRequest {
    pub device: String,
    pub since: i64,
    pub reads_since: i64,
}

/// Request body for `msg_read` (`MessageCenter.cpp:610-614`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgReadRequest {
    pub upto: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// Request body for `msg_typing` (`MessageCenter.cpp:861-882`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgTypingRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<bool>,
}

/// One incoming encrypted message envelope returned in `msg_fetch`'s `"messages"` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingEnvelope {
    pub id: i64,
    pub from: String,
    pub to: String,
    pub from_device: String,
    pub mid: String,
    pub group: i32,
    pub eph: String,
    pub nonce: String,
    pub ct: String,
    pub at: i64,
}

impl IncomingEnvelope {
    /// Parses one JSON object from `msg_fetch.messages` with Qt-compatible defaults.
    pub fn from_json(v: &Value) -> Self {
        let obj = v.as_object();
        Self {
            id: val_i64(obj.and_then(|o| o.get("id"))),
            from: val_str(obj.and_then(|o| o.get("from"))),
            to: val_str(obj.and_then(|o| o.get("to"))),
            from_device: val_str(obj.and_then(|o| o.get("from_device"))),
            mid: val_str(obj.and_then(|o| o.get("mid"))),
            group: val_i32(obj.and_then(|o| o.get("group")), 0),
            eph: val_str(obj.and_then(|o| o.get("eph"))),
            nonce: val_str(obj.and_then(|o| o.get("nonce"))),
            ct: val_str(obj.and_then(|o| o.get("ct"))),
            at: val_i64(obj.and_then(|o| o.get("at"))),
        }
    }
}

/// Constructs the E2E associated data (`MessageCenter::aad`, line 330):
/// `"oviora-msg-v1|<from_lower>|<to_lower>|<mid>"`.
pub fn message_aad(from: &str, to: &str, mid: &str) -> Vec<u8> {
    format!(
        "oviora-msg-v1|{}|{}|{}",
        from.to_lowercase(),
        to.to_lowercase(),
        mid
    )
    .into_bytes()
}

/// Conversation key in read marks (`MessageCenter::convKey`, line 561):
/// `"#<group>"` when `group != 0`, else `peer.to_lowercase()`.
pub fn conv_key(group: i32, peer: &str) -> String {
    if group != 0 {
        format!("#{group}")
    } else {
        peer.to_lowercase()
    }
}

/// Typing map key (`MessageCenter.cpp:663, 790`):
/// `"#<group>|<user>"` for groups (preserving user case), `user.to_lowercase()` for direct chats.
pub fn typing_key(group: i32, user: &str) -> String {
    if group != 0 {
        format!("#{group}|{user}")
    } else {
        user.to_lowercase()
    }
}

/// Trust-store key `"<user_lower>|<device>"` (`MessageCenter.cpp:297, 1031`).
pub fn trust_key(user: &str, device: &str) -> String {
    format!("{}|{device}", user.to_lowercase())
}

/// Trims and limits outgoing message text to `MAX_TEXT` UTF-16 code units (`MessageCenter.cpp:353`).
pub fn prepare_outgoing_text(text_in: &str) -> String {
    truncate_utf16_no_split(text_in.trim(), MAX_TEXT).to_string()
}

/// Formats the plaintext JSON payload that gets encrypted (`MessageCenter.cpp:412, 469`):
/// `{"at":<at_ms>,"t":"<text>"}` (compact JSON; Qt sorts object keys alphabetically).
pub fn encode_plaintext_body(text: &str, at_ms: i64) -> Vec<u8> {
    // Qt's QJsonObject stores keys in lexicographical order: "at" before "t".
    let mut map = Map::new();
    map.insert("at".to_string(), json!(at_ms));
    map.insert("t".to_string(), json!(text));
    serde_json::to_vec(&Value::Object(map)).unwrap_or_default()
}

/// Outcome of ingesting an `e2e_keys` server reply into `KeyStore`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyIngestResult {
    pub trusted_changed: bool,
    pub keys_changed: bool,
}

/// In-memory device keys and TOFU trust store (`keys`, `trusted`, `key_changed` in `MessageCenter`).
#[derive(Debug, Clone, Default)]
pub struct KeyStore {
    pub keys: HashMap<String, Vec<DeviceKey>>,
    pub trusted: HashMap<String, oviora_crypto::PublicKey>,
    pub key_changed: HashMap<String, bool>,
}

impl KeyStore {
    /// Parses an `e2e_keys` reply, updates device lists, and performs trust-on-first-use checks
    /// (`MessageCenter::loadKeys`, lines 280-317).
    pub fn ingest_e2e_keys(&mut self, reply: &Value, me: &str) -> KeyIngestResult {
        let Some(all) = reply.get("keys").and_then(Value::as_object) else {
            return KeyIngestResult::default();
        };
        let me_lower = me.to_lowercase();
        let mut trusted_changed = false;
        let mut keys_changed = false;

        for (raw_user, raw_devices) in all {
            let user = raw_user.to_lowercase();
            let mut devices = Vec::new();
            let mut changed = false;
            if let Some(arr) = raw_devices.as_array() {
                for v in arr {
                    let Some(o) = v.as_object() else { continue };
                    let device = val_str(o.get("device"));
                    let pub_bytes = from_base64(&val_str(o.get("pub")));
                    let Ok(pub_key): Result<oviora_crypto::PublicKey, _> = pub_bytes.try_into()
                    else {
                        continue;
                    };
                    if device.is_empty() {
                        continue;
                    }
                    let tkey = format!("{user}|{device}");
                    match self.trusted.get(&tkey) {
                        None => {
                            self.trusted.insert(tkey, pub_key);
                            trusted_changed = true;
                        }
                        Some(existing) if existing != &pub_key => {
                            changed = true;
                        }
                        Some(_) => {}
                    }
                    devices.push(DeviceKey { device, pub_key });
                }
            }
            if self.keys.get(&user) != Some(&devices) {
                self.keys.insert(user.clone(), devices);
                keys_changed = true;
            }
            if user != me_lower && self.key_changed.get(&user).copied().unwrap_or(false) != changed
            {
                self.key_changed.insert(user, changed);
                keys_changed = true;
            }
        }

        KeyIngestResult {
            trusted_changed,
            keys_changed,
        }
    }

    /// Trusts the friend's current device keys and clears their warning flag (`MessageCenter::confirmKeys`).
    pub fn confirm_keys(&mut self, friend_name: &str) {
        let user = friend_name.to_lowercase();
        if let Some(devices) = self.keys.get(&user) {
            for k in devices {
                self.trusted.insert(format!("{user}|{}", k.device), k.pub_key);
            }
        }
        self.key_changed.insert(user, false);
    }

    /// Finds the sender device's public key (`MessageCenter::decryptOne`, lines 528-533).
    pub fn find_sender_pub(&self, from: &str, from_device: &str) -> Option<oviora_crypto::PublicKey> {
        let mut found = None;
        if let Some(devices) = self.keys.get(&from.to_lowercase()) {
            for k in devices {
                if k.device == from_device {
                    found = Some(k.pub_key);
                }
            }
        }
        found
    }

    /// Selects recipient devices for `user`, skipping `(me, my_device_id)` and optionally capping
    /// at `max_devices` (`8` for group members in `MessageCenter.cpp:474`).
    pub fn select_recipient_devices(
        &self,
        user: &str,
        me: &str,
        my_device_id: &str,
        max_devices: Option<usize>,
    ) -> Vec<DeviceKey> {
        let user_lower = user.to_lowercase();
        let me_lower = me.to_lowercase();
        let Some(devices) = self.keys.get(&user_lower) else {
            return Vec::new();
        };
        let slice = match max_devices {
            Some(cap) => &devices[..devices.len().min(cap)],
            None => devices.as_slice(),
        };
        slice
            .iter()
            .filter(|k| !(user_lower == me_lower && k.device == my_device_id))
            .cloned()
            .collect()
    }

    /// Computes the 12-group-of-5-digits safety code with `friend_name` (`MessageCenter::safetyCode`,
    /// lines 999-1025). Returns `None` if the friend has no known devices.
    pub fn safety_code(
        &self,
        me: &str,
        my_pub: &oviora_crypto::PublicKey,
        friend_name: &str,
    ) -> Option<String> {
        let theirs = self.keys.get(&friend_name.to_lowercase())?;
        if theirs.is_empty() {
            return None;
        }
        let mine_hash = user_keys_hash(self.keys.get(&me.to_lowercase()), Some(my_pub));
        let other_hash = user_keys_hash(Some(theirs), None);
        let fp = oviora_crypto::fingerprint(&mine_hash, &other_hash);
        let mut out = String::with_capacity(12 * 6 - 1);
        for i in 0..12 {
            if i > 0 {
                out.push(' ');
            }
            let v = ((u32::from(fp[i * 2]) << 8) | u32::from(fp[i * 2 + 1])) % 100_000;
            out.push_str(&format!("{v:05}"));
        }
        Some(out)
    }
}

fn user_keys_hash(
    devices: Option<&Vec<DeviceKey>>,
    also: Option<&oviora_crypto::PublicKey>,
) -> [u8; 32] {
    let mut sorted: Vec<[u8; 32]> = devices
        .map(|d| d.iter().map(|k| k.pub_key).collect())
        .unwrap_or_default();
    if let Some(p) = also
        && !sorted.contains(p)
    {
        sorted.push(*p);
    }
    sorted.sort();
    let mut h = Sha256::new();
    for k in &sorted {
        h.update(k);
    }
    h.finalize().into()
}

/// Identifies the local sending device and account for encryption helpers.
#[derive(Debug, Clone, Copy)]
pub struct SenderIdentity<'a> {
    pub priv_key: &'a oviora_crypto::PrivateKey,
    pub user: &'a str,
    pub device_id: &'a str,
}

/// Encrypts `plain` for every selected device of `user`, skipping `(sender.user, sender.device_id)`.
/// Matches `MessageCenter::encryptFor` (`MessageCenter.cpp:333-349`).
pub fn encrypt_for(
    sender: SenderIdentity<'_>,
    user: &str,
    devices: &[DeviceKey],
    plain: &[u8],
    aad: &[u8],
    attach_user: Option<&str>,
) -> Vec<EncryptedItem> {
    let user_lower = user.to_lowercase();
    let me_lower = sender.user.to_lowercase();
    let mut items = Vec::new();
    for k in devices {
        if user_lower == me_lower && k.device == sender.device_id {
            continue;
        }
        let Ok(sealed) = oviora_crypto::encrypt(sender.priv_key, &k.pub_key, aad, plain) else {
            continue;
        };
        items.push(EncryptedItem {
            device: k.device.clone(),
            eph: to_base64(&sealed.eph_pub),
            nonce: to_base64(&sealed.nonce),
            ct: to_base64(&sealed.ct),
            user: attach_user.map(str::to_string),
        });
    }
    items
}

/// Deterministic variant of [`encrypt_for`] with caller-chosen ephemeral key and nonce for test vectors.
pub fn encrypt_for_with(
    sender_priv: &oviora_crypto::PrivateKey,
    recipient: &DeviceKey,
    eph_priv: &oviora_crypto::PrivateKey,
    nonce: &[u8; oviora_crypto::NONCE_SIZE],
    plain: &[u8],
    aad: &[u8],
    attach_user: Option<&str>,
) -> Result<EncryptedItem, oviora_crypto::Error> {
    let mut ct = Vec::with_capacity(plain.len() + oviora_crypto::TAG_SIZE);
    ct.extend_from_slice(plain);
    let (eph_pub, tag) = oviora_crypto::encrypt_detached_with(
        sender_priv,
        &recipient.pub_key,
        eph_priv,
        nonce,
        aad,
        &mut ct,
    )?;
    ct.extend_from_slice(&tag);
    Ok(EncryptedItem {
        device: recipient.device.clone(),
        eph: to_base64(&eph_pub),
        nonce: to_base64(nonce),
        ct: to_base64(&ct),
        user: attach_user.map(str::to_string),
    })
}

/// Builds a direct `msg_send` request (`MessageCenter::sendDirect`, lines 404-417).
/// Returns `Err(turkish_message)` when the recipient has no known device keys.
pub fn build_direct_send_request(
    sender: SenderIdentity<'_>,
    to: &str,
    mid: &str,
    text: &str,
    at_ms: i64,
    key_store: &KeyStore,
) -> Result<MsgSendDirectRequest, String> {
    let theirs = key_store
        .keys
        .get(&to.to_lowercase())
        .cloned()
        .unwrap_or_default();
    if theirs.is_empty() {
        return Err(format!(
            "{to} henüz mesajlaşmayı açmamış (uygulaması güncel değil ya da hiç giriş yapmamış)."
        ));
    }
    let plain = encode_plaintext_body(text, at_ms);
    let ad = message_aad(sender.user, to, mid);
    let to_items = encrypt_for(sender, to, &theirs, &plain, &ad, None);
    let my_devices = key_store
        .keys
        .get(&sender.user.to_lowercase())
        .cloned()
        .unwrap_or_default();
    let self_items = encrypt_for(sender, sender.user, &my_devices, &plain, &ad, None);
    Ok(MsgSendDirectRequest {
        to: to.to_string(),
        mid: mid.to_string(),
        from_device: sender.device_id.to_string(),
        items: to_items,
        self_items,
    })
}

/// Builds a group `msg_send` request (`MessageCenter::sendGroupNow`, lines 460-489).
/// Caps each member to `MAX_GROUP_MEMBER_DEVICES` (8) devices and attaches `"user"` on each copy.
pub fn build_group_send_request(
    sender: SenderIdentity<'_>,
    group: i32,
    members: &[String],
    mid: &str,
    text: &str,
    at_ms: i64,
    key_store: &KeyStore,
) -> Result<MsgSendGroupRequest, String> {
    if members.is_empty() {
        return Err("Grupta senden başka kimse yok.".to_string());
    }
    let plain = encode_plaintext_body(text, at_ms);
    let mut items = Vec::new();
    for member in members {
        let devices = key_store.select_recipient_devices(
            member,
            sender.user,
            sender.device_id,
            Some(MAX_GROUP_MEMBER_DEVICES),
        );
        let ad = message_aad(sender.user, member, mid);
        items.extend(encrypt_for(
            sender,
            member,
            &devices,
            &plain,
            &ad,
            Some(member),
        ));
    }
    if items.is_empty() {
        return Err("Gruptakilerin hiçbiri henüz mesajlaşmayı açmamış.".to_string());
    }
    let my_devices = key_store
        .keys
        .get(&sender.user.to_lowercase())
        .cloned()
        .unwrap_or_default();
    let self_items = encrypt_for(
        sender,
        sender.user,
        &my_devices,
        &plain,
        &message_aad(sender.user, sender.user, mid),
        None,
    );
    Ok(MsgSendGroupRequest {
        group,
        mid: mid.to_string(),
        from_device: sender.device_id.to_string(),
        items,
        self_items,
    })
}

/// Decrypts one incoming `msg_fetch` envelope (`MessageCenter::decryptOne`, lines 522-557).
pub fn decrypt_one(
    envelope: &IncomingEnvelope,
    my_priv: &oviora_crypto::PrivateKey,
    me: &str,
    key_store: &KeyStore,
) -> Option<Message> {
    let sender_pub = key_store.find_sender_pub(&envelope.from, &envelope.from_device)?;
    let eph: oviora_crypto::PublicKey = from_base64(&envelope.eph).try_into().ok()?;
    let nonce: [u8; oviora_crypto::NONCE_SIZE] = from_base64(&envelope.nonce).try_into().ok()?;
    let ct = from_base64(&envelope.ct);
    if ct.len() < oviora_crypto::TAG_SIZE {
        return None;
    }
    let ad = message_aad(&envelope.from, &envelope.to, &envelope.mid);
    let plain = oviora_crypto::decrypt(my_priv, &sender_pub, &eph, &nonce, &ad, &ct).ok()?;
    let body = serde_json::from_slice::<Value>(&plain)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mine = envelope.from.to_lowercase() == me.to_lowercase();
    let peer = if envelope.group != 0 {
        envelope.from.clone()
    } else if mine {
        envelope.to.clone()
    } else {
        envelope.from.clone()
    };
    let text = truncate_utf16_no_split(&val_str(body.get("t")), MAX_TEXT).to_string();
    Some(Message {
        id: envelope.id,
        mid: envelope.mid.clone(),
        peer,
        group: envelope.group,
        mine,
        text,
        sat: envelope.at,
        at: envelope.at * 1000,
        failed: false,
    })
}

/// Fallback message stored when [`decrypt_one`] fails (`MessageCenter::takeFetched`, lines 775-784).
pub fn undecryptable_fallback(envelope: &IncomingEnvelope) -> Message {
    Message {
        id: envelope.id,
        mid: envelope.mid.clone(),
        peer: envelope.from.clone(),
        group: envelope.group,
        mine: false,
        text: UNDECRYPTABLE_TEXT.to_string(),
        at: envelope.at * 1000,
        sat: 0,
        failed: true,
    }
}

/// Incoming toast notification produced by `apply_fetched_messages`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingNotification {
    pub from: String,
    pub preview: String,
    pub group: i32,
}

/// Result of `MessageState::apply_fetch_state`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StateApplyResult {
    pub reads_changed: bool,
    pub typing_changed: bool,
}

/// Result of `MessageState::apply_fetched_messages`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedApplyResult {
    pub messages_changed: bool,
    pub last_id_changed: bool,
    pub typing_changed: bool,
    pub notifications: Vec<IncomingNotification>,
}

/// Sans-IO conversation, unread, read-mark, and typing state of `MessageCenter`.
#[derive(Debug, Clone, Default)]
pub struct MessageState {
    pub messages: Vec<Message>,
    pub unread_count: HashMap<String, i32>,
    pub group_unread: HashMap<i32, i32>,
    pub my_read: HashMap<String, i64>,
    pub read_sent: HashMap<String, i64>,
    pub peer_read: HashMap<String, i64>,
    pub group_read: HashMap<i32, HashMap<String, i64>>,
    pub reads_last: i64,
    pub typing_until: HashMap<String, i64>,
    pub last_id: i64,
}

impl MessageState {
    pub fn unread_total(&self) -> i32 {
        self.unread_count.values().sum::<i32>() + self.group_unread.values().sum::<i32>()
    }

    /// Recomputes `unread_count` and `group_unread` (`MessageCenter::recomputeUnread`, lines 569-591).
    /// Returns `true` when either map changed.
    pub fn recompute_unread(&mut self, open_key: &str) -> bool {
        let mut direct: HashMap<String, i32> = HashMap::new();
        let mut groups: HashMap<i32, i32> = HashMap::new();
        for m in &self.messages {
            if m.mine {
                continue;
            }
            let key = conv_key(m.group, &m.peer);
            if key == open_key || m.sat <= self.my_read.get(&key).copied().unwrap_or(0) {
                continue;
            }
            if m.group != 0 {
                *groups.entry(m.group).or_insert(0) += 1;
            } else {
                *direct.entry(m.peer.to_lowercase()).or_insert(0) += 1;
            }
        }
        if direct == self.unread_count && groups == self.group_unread {
            return false;
        }
        self.unread_count = direct;
        self.group_unread = groups;
        true
    }

    /// Marks the open conversation read up to its newest incoming message and returns the `msg_read`
    /// request if the server needs to be notified (`MessageCenter::markOpenRead`, lines 593-619).
    pub fn mark_open_read(
        &mut self,
        open_group: i32,
        open_with: &str,
        send_to_server: bool,
    ) -> (bool, Option<MsgReadRequest>) {
        let key = if open_group != 0 {
            conv_key(open_group, "")
        } else if open_with.is_empty() {
            String::new()
        } else {
            open_with.to_lowercase()
        };
        if key.is_empty() {
            return (false, None);
        }
        let mut newest = 0i64;
        for m in &self.messages {
            if !m.mine && conv_key(m.group, &m.peer) == key {
                newest = newest.max(m.sat);
            }
        }
        let mut local_saved = false;
        if newest > self.my_read.get(&key).copied().unwrap_or(0) {
            self.my_read.insert(key.clone(), newest);
            local_saved = true;
        }
        if !send_to_server || newest <= self.read_sent.get(&key).copied().unwrap_or(0) {
            return (local_saved, None);
        }
        self.read_sent.insert(key, newest);
        let req = if open_group != 0 {
            MsgReadRequest {
                upto: newest,
                group: Some(open_group),
                to: None,
            }
        } else {
            MsgReadRequest {
                upto: newest,
                group: None,
                to: Some(open_with.to_string()),
            }
        };
        (local_saved, Some(req))
    }

    /// Applies `reads_last`, `reads`, and `typing` from a `msg_fetch` reply
    /// (`MessageCenter::takeState`, lines 621-676).
    pub fn apply_fetch_state(&mut self, reply: &Value, me: &str, now_ms: i64) -> StateApplyResult {
        let Some(obj) = reply.as_object() else {
            return StateApplyResult::default();
        };
        let me_lower = me.to_lowercase();
        let mut reads_changed = false;
        let mut typing_changed = false;

        if obj.contains_key("reads_last") {
            self.reads_last = self.reads_last.max(val_i64(obj.get("reads_last")));
        }
        if let Some(Value::Array(reads)) = obj.get("reads") {
            for v in reads {
                let Some(o) = v.as_object() else { continue };
                let reader = val_str(o.get("reader")).to_lowercase();
                let group = val_i32(o.get("group"), 0);
                let upto = val_i64(o.get("upto"));
                if reader == me_lower {
                    let key = if group != 0 {
                        conv_key(group, "")
                    } else {
                        val_str(o.get("peer")).to_lowercase()
                    };
                    if upto > self.my_read.get(&key).copied().unwrap_or(0) {
                        self.my_read.insert(key.clone(), upto);
                        reads_changed = true;
                    }
                    let prev_sent = self.read_sent.get(&key).copied().unwrap_or(0);
                    self.read_sent.insert(key, prev_sent.max(upto));
                } else if group != 0 {
                    let entry = self
                        .group_read
                        .entry(group)
                        .or_default()
                        .entry(reader)
                        .or_insert(0);
                    if upto > *entry {
                        *entry = upto;
                        reads_changed = true;
                    }
                } else if upto > self.peer_read.get(&reader).copied().unwrap_or(0) {
                    self.peer_read.insert(reader, upto);
                    reads_changed = true;
                }
            }
        }
        if let Some(Value::Array(typing)) = obj.get("typing") {
            let until = now_ms + TYPING_TTL_MS;
            let mut now_typing = HashMap::new();
            for v in typing {
                let Some(o) = v.as_object() else { continue };
                let group = val_i32(o.get("group"), 0);
                let user = val_str(o.get("user"));
                now_typing.insert(typing_key(group, &user), until);
            }
            let prev_keys: HashSet<&String> = self.typing_until.keys().collect();
            let next_keys: HashSet<&String> = now_typing.keys().collect();
            if prev_keys != next_keys {
                typing_changed = true;
            }
            self.typing_until = now_typing;
        }

        StateApplyResult {
            reads_changed,
            typing_changed,
        }
    }

    /// Removes expired typing indicators (`MessageCenter` typing timer, lines 95-104).
    pub fn expire_typing(&mut self, now_ms: i64) -> bool {
        let before = self.typing_until.len();
        self.typing_until.retain(|_, until| *until > now_ms);
        self.typing_until.len() != before
    }

    /// Computes delivery/read status for one outgoing message (`MessageCenter::chat()`, lines 936-950).
    pub fn delivery_status(&self, msg: &Message, group_member_count: usize) -> Option<DeliveryStatus> {
        if !msg.mine {
            return None;
        }
        if msg.failed {
            return Some(DeliveryStatus::Failed);
        }
        if msg.id == 0 {
            return Some(DeliveryStatus::Sending);
        }
        if msg.sat <= 0 {
            return Some(DeliveryStatus::Sent);
        }
        if msg.group != 0 {
            let seen = self
                .group_read
                .get(&msg.group)
                .map(|m| m.values().filter(|&&mark| mark >= msg.sat).count())
                .unwrap_or(0);
            Some(DeliveryStatus::SeenBy {
                seen,
                total: group_member_count,
            })
        } else if self
            .peer_read
            .get(&msg.peer.to_lowercase())
            .copied()
            .unwrap_or(0)
            >= msg.sat
        {
            Some(DeliveryStatus::Read)
        } else {
            Some(DeliveryStatus::Sent)
        }
    }

    /// Processes a page of fetched envelopes (`MessageCenter::takeFetched`, lines 758-809).
    pub fn apply_fetched_messages(
        &mut self,
        envelopes: &[IncomingEnvelope],
        my_priv: &oviora_crypto::PrivateKey,
        me: &str,
        key_store: &KeyStore,
        open_key: &str,
        known_groups: Option<&HashSet<i32>>,
    ) -> FetchedApplyResult {
        let prev_last_id = self.last_id;
        let mut res = FetchedApplyResult::default();
        for env in envelopes {
            self.last_id = self.last_id.max(env.id);
            if self.messages.iter().any(|m| m.mid == env.mid) {
                continue;
            }
            if env.group != 0
                && let Some(groups) = known_groups
                && !groups.contains(&env.group)
            {
                continue;
            }
            let msg = decrypt_one(env, my_priv, me, key_store)
                .unwrap_or_else(|| undecryptable_fallback(env));
            if !msg.mine {
                let tkey = typing_key(msg.group, &msg.peer);
                if self.typing_until.remove(&tkey).is_some() {
                    res.typing_changed = true;
                }
                let key = conv_key(msg.group, &msg.peer);
                if key != open_key && msg.sat > self.my_read.get(&key).copied().unwrap_or(0) {
                    res.notifications.push(IncomingNotification {
                        from: msg.peer.clone(),
                        preview: truncate_utf16_no_split(&msg.text, 80).to_string(),
                        group: msg.group,
                    });
                }
            }
            self.messages.push(msg);
            res.messages_changed = true;
        }
        res.last_id_changed = self.last_id != prev_last_id;
        if res.messages_changed {
            self.messages.sort_by_key(|m| m.at);
        }
        res
    }

    /// Serializes history, trusted keys, and read marks to the plain JSON string stored inside
    /// `mesajlar.dat` (before DPAPI wrapping; `MessageCenter::save`, lines 1111-1149).
    pub fn serialize_local_store(&self, me: &str, key_store: &KeyStore) -> Option<String> {
        let me_lower = me.to_lowercase();
        if me_lower.is_empty() {
            return None;
        }
        let mut per_peer: HashMap<String, usize> = HashMap::new();
        let mut direct_rev = Vec::new();
        let mut group_rev = Vec::new();
        for m in self.messages.iter().rev() {
            let key = conv_key(m.group, &m.peer);
            let count = per_peer.entry(key).or_insert(0);
            *count += 1;
            if *count > KEEP_PER_FRIEND {
                continue;
            }
            let mut o = Map::new();
            o.insert("at".to_string(), json!(m.at));
            o.insert("failed".to_string(), json!(m.failed));
            if m.group != 0 {
                o.insert("group".to_string(), json!(m.group));
            }
            o.insert("id".to_string(), json!(m.id));
            o.insert("mid".to_string(), json!(m.mid));
            o.insert("mine".to_string(), json!(m.mine));
            o.insert("peer".to_string(), json!(m.peer));
            o.insert("sat".to_string(), json!(m.sat));
            o.insert("text".to_string(), json!(m.text));
            if m.group != 0 {
                group_rev.push(Value::Object(o));
            } else {
                direct_rev.push(Value::Object(o));
            }
        }
        direct_rev.reverse();
        group_rev.reverse();

        let mut trusted_obj = Map::new();
        let mut tkeys: Vec<&String> = key_store.trusted.keys().collect();
        tkeys.sort();
        for k in tkeys {
            trusted_obj.insert(k.clone(), json!(to_base64(&key_store.trusted[k])));
        }

        let marks_obj = |h: &HashMap<String, i64>| -> Value {
            let mut o = Map::new();
            let mut ks: Vec<&String> = h.keys().collect();
            ks.sort();
            for k in ks {
                o.insert(k.clone(), json!(h[k]));
            }
            Value::Object(o)
        };

        let mut groups_obj = Map::new();
        let mut gids: Vec<i32> = self.group_read.keys().copied().collect();
        gids.sort();
        for gid in gids {
            groups_obj.insert(gid.to_string(), marks_obj(&self.group_read[&gid]));
        }

        let all = json!({
            "user": me_lower,
            "last": self.last_id,
            "trusted": Value::Object(trusted_obj),
            "messages": Value::Array(direct_rev),
            "group_messages": Value::Array(group_rev),
            "reads": {
                "last": self.reads_last,
                "mine": marks_obj(&self.my_read),
                "sent": marks_obj(&self.read_sent),
                "peers": marks_obj(&self.peer_read),
                "groups": Value::Object(groups_obj),
            }
        });
        serde_json::to_string(&all).ok()
    }

    /// Loads history, trusted keys, and read marks from the plain JSON of `mesajlar.dat`
    /// (`MessageCenter::load`, lines 1051-1107). Returns `false` if JSON belongs to another user.
    pub fn load_local_store(
        &mut self,
        plain_json: &str,
        me: &str,
        key_store: &mut KeyStore,
    ) -> bool {
        let Ok(Value::Object(all)) = serde_json::from_str::<Value>(plain_json) else {
            return false;
        };
        let me_lower = me.to_lowercase();
        if val_str(all.get("user")) != me_lower {
            return false;
        }
        self.last_id = val_i64(all.get("last"));
        if let Some(Value::Object(t)) = all.get("trusted") {
            for (k, v) in t {
                if let Ok(pub_key) = from_base64(&val_str(Some(v))).try_into() {
                    key_store.trusted.insert(k.clone(), pub_key);
                }
            }
        }
        self.messages.clear();
        for list_name in ["messages", "group_messages"] {
            if let Some(Value::Array(arr)) = all.get(list_name) {
                for v in arr {
                    let Some(o) = v.as_object() else { continue };
                    let id = val_i64(o.get("id"));
                    let mine = val_bool(o.get("mine"), false);
                    let at = val_i64(o.get("at"));
                    let sat = if o.contains_key("sat") {
                        val_i64(o.get("sat"))
                    } else if mine {
                        0
                    } else {
                        at / 1000
                    };
                    let mut failed = val_bool(o.get("failed"), false);
                    if mine && id == 0 {
                        failed = true;
                    }
                    self.messages.push(Message {
                        id,
                        mid: val_str(o.get("mid")),
                        peer: val_str(o.get("peer")),
                        group: val_i32(o.get("group"), 0),
                        mine,
                        text: val_str(o.get("text")),
                        at,
                        sat,
                        failed,
                    });
                }
            }
        }
        self.messages.sort_by_key(|m| m.at);
        if let Some(Value::Object(marks)) = all.get("reads") {
            self.reads_last = val_i64(marks.get("last"));
            for (field, target) in [
                ("mine", &mut self.my_read),
                ("sent", &mut self.read_sent),
                ("peers", &mut self.peer_read),
            ] {
                if let Some(Value::Object(o)) = marks.get(field) {
                    for (k, v) in o {
                        target.insert(k.clone(), val_i64(Some(v)));
                    }
                }
            }
            if let Some(Value::Object(g)) = marks.get("groups") {
                for (gid_str, members_val) in g {
                    let gid = gid_str.parse::<i32>().unwrap_or(0);
                    if let Some(Value::Object(members)) = members_val.as_object().map(|_| members_val)
                    {
                        let entry = self.group_read.entry(gid).or_default();
                        for (mkey, mval) in members {
                            entry.insert(mkey.clone(), val_i64(Some(mval)));
                        }
                    }
                }
            }
        } else {
            // Legacy history from before read marks: mark all received messages as read.
            for m in &self.messages {
                if !m.mine {
                    let key = conv_key(m.group, &m.peer);
                    let entry = self.my_read.entry(key).or_insert(0);
                    *entry = (*entry).max(m.sat);
                }
            }
        }
        self.recompute_unread("");
        true
    }
}
