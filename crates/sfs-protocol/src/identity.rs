//! Persistent Ed25519 peer identity, minimal RFC 5280 self-signed X.509 v3 certificates,
//! Ed25519 certificate verification, SAS verification code derivation, and trusted peer store.
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Platform-tuned default/bounds for in-flight transfer buffer memory (MiB).
pub const MIN_BUFFER_MIB: u32 = 4;
#[cfg(any(target_os = "android", target_os = "ios"))]
pub const DEFAULT_BUFFER_MIB: u32 = 48;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub const DEFAULT_BUFFER_MIB: u32 = 256;
pub const MAX_BUFFER_MIB: u32 = 1024;

/// Operating system identifier advertised during discovery and handshake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerOs {
    Linux,
    MacOs,
    Windows,
    Android,
    Ios,
    #[default]
    Other,
}

impl PeerOs {
    pub fn current() -> Self {
        #[cfg(target_os = "android")]
        {
            Self::Android
        }
        #[cfg(target_os = "ios")]
        {
            Self::Ios
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(any(
            target_os = "android",
            target_os = "ios",
            target_os = "linux",
            target_os = "macos",
            windows
        )))]
        {
            Self::Other
        }
    }

    pub fn from_wire_str(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "linux" => Self::Linux,
            "macos" => Self::MacOs,
            "windows" => Self::Windows,
            "android" => Self::Android,
            "ios" => Self::Ios,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Linux => "Linux",
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
            Self::Android => "Android",
            Self::Ios => "iOS",
            Self::Other => "Unknown",
        }
    }

    pub fn is_mobile(self) -> bool {
        matches!(self, Self::Android | Self::Ios)
    }
}

/// Device form factor advertised alongside OS for adaptive UI icons and scheduling hints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceForm {
    #[default]
    Desktop,
    Phone,
    Tablet,
    Other,
}

impl DeviceForm {
    pub fn current() -> Self {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Self::Phone
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            Self::Desktop
        }
    }

    pub fn from_wire_str(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "desktop" => Self::Desktop,
            "phone" => Self::Phone,
            "tablet" => Self::Tablet,
            _ => Self::Other,
        }
    }

    pub fn wire_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Phone => "phone",
            Self::Tablet => "tablet",
            Self::Other => "other",
        }
    }
}

/// Access scope policy on the controlled (serving) device.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AccessScope {
    /// Allow browsing and syncing any accessible local disk directory (default for personal dual-device use).
    #[default]
    FullAccess,
    /// Restrict browsing and syncing strictly to this whitelist of root directories.
    RestrictedRoots { roots: Vec<PathBuf> },
}

/// Visual + numeric Short Authentication String (SAS) derived from TLS 1.3 exporter + both public keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SasCode {
    /// 6-digit code formatted as "123 456".
    pub digits: String,
    /// Three color palette indices (0..8) for quick visual confirmation.
    pub colors: [u8; 3],
}

impl SasCode {
    pub fn from_exporter_bytes(bytes: &[u8; 32]) -> Self {
        let num = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
        let digits = format!("{:03} {:03}", num / 1000, num % 1000);
        let colors = [bytes[4] % 8, bytes[5] % 8, bytes[6] % 8];
        Self { digits, colors }
    }
}

/// Compute stable 32-char lowercase hex device ID from a 32-byte Ed25519 public key.
pub fn device_id_from_pubkey(pubkey: &[u8; 32]) -> String {
    let digest = Sha256::digest(pubkey);
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn short_id(device_id: &str) -> String {
    let mut chars = device_id.chars();
    let head: String = chars.by_ref().take(4).collect();
    let tail: String = chars.take(4).collect();
    if tail.chars().count() == 4 {
        format!("{head}-{tail}")
    } else {
        device_id.to_owned()
    }
}

/// Persistent local device Ed25519 identity + generated self-signed X.509 certificate.
#[derive(Clone)]
pub struct LocalIdentity {
    pub device_id: String,
    pub pubkey: [u8; 32],
    pkcs8_der: Vec<u8>,
    cert_der: Vec<u8>,
}

impl LocalIdentity {
    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir)?;
        let key_path = data_dir.join("peer_key.pkcs8");
        let pkcs8_der = if key_path.exists() {
            fs::read(&key_path)
                .with_context(|| format!("无法读取本机联机密钥 {}", key_path.display()))?
        } else {
            let rng = SystemRandom::new();
            let doc = Ed25519KeyPair::generate_pkcs8(&rng)
                .map_err(|_| anyhow::anyhow!("无法生成 Ed25519 联机密钥"))?;
            let bytes = doc.as_ref().to_vec();
            write_secret_file(&key_path, &bytes)?;
            bytes
        };
        Self::from_pkcs8(pkcs8_der)
    }

    /// Create an ephemeral identity in memory (useful for tests).
    pub fn generate_ephemeral() -> Result<Self> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| anyhow::anyhow!("无法生成临时 Ed25519 密钥"))?;
        Self::from_pkcs8(doc.as_ref().to_vec())
    }

    pub fn from_pkcs8(pkcs8_der: Vec<u8>) -> Result<Self> {
        let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8_der)
            .or_else(|_| Ed25519KeyPair::from_pkcs8_maybe_unchecked(&pkcs8_der))
            .map_err(|_| anyhow::anyhow!("本机联机密钥格式无效"))?;
        let pubkey: [u8; 32] = key_pair
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| anyhow::anyhow!("Ed25519 公钥长度无效"))?;
        let device_id = device_id_from_pubkey(&pubkey);
        let cert_der = build_self_signed_ed25519_cert(&key_pair, &device_id)?;
        Ok(Self {
            device_id,
            pubkey,
            pkcs8_der,
            cert_der,
        })
    }

    pub fn cert_der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.cert_der.clone())
    }

    pub fn private_key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8_der.clone()))
    }
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".peer-key-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

// --- Minimal RFC 5280 / RFC 8410 DER X.509 v3 Ed25519 certificate builder & parser ---

// OID 1.3.101.112 (id-Ed25519)
const OID_ED25519: &[u8] = &[0x06, 0x03, 0x2b, 0x65, 0x70];
// OID 2.5.4.3 (commonName)
const OID_CN: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
// OID 2.5.29.19 (basicConstraints)
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x06, 0x03, 0x55, 0x1d, 0x13];
// OID 2.5.29.17 (subjectAltName)
const OID_SAN: &[u8] = &[0x06, 0x03, 0x55, 0x1d, 0x11];

fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 6);
    out.push(tag);
    let len = value.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(value);
    out
}

fn der_seq(parts: &[&[u8]]) -> Vec<u8> {
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(p);
    }
    der_tlv(0x30, &body)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 1);
    body.push(0x00); // 0 unused bits
    body.extend_from_slice(bytes);
    der_tlv(0x03, &body)
}

fn build_self_signed_ed25519_cert(key_pair: &Ed25519KeyPair, device_id: &str) -> Result<Vec<u8>> {
    // Version [0] EXPLICIT INTEGER 2 (v3)
    let version = der_tlv(0xa0, &der_tlv(0x02, &[0x02]));

    // Positive 8-byte serial number derived from device_id (stable & positive)
    let mut serial_bytes = [0u8; 8];
    let hash = Sha256::digest(device_id.as_bytes());
    serial_bytes.copy_from_slice(&hash[..8]);
    serial_bytes[0] = (serial_bytes[0] & 0x7f) | 0x01;
    let serial = der_tlv(0x02, &serial_bytes);

    // AlgorithmIdentifier: Ed25519 (no parameters per RFC 8410)
    let alg_id = der_seq(&[OID_ED25519]);

    // Name: CN = "sfs-<device_id>"
    let cn_val = format!("sfs-{device_id}");
    let cn_str = der_tlv(0x0c, cn_val.as_bytes()); // UTF8String
    let atv = der_seq(&[OID_CN, &cn_str]);
    let rdn = der_tlv(0x31, &atv); // SET
    let name = der_seq(&[&rdn]);

    // Validity: 2020-01-01 to 2099-12-31 (tolerant of LAN clock skew)
    let not_before = der_tlv(0x17, b"200101000000Z"); // UTCTime
    let not_after = der_tlv(0x18, b"20991231235959Z"); // GeneralizedTime
    let validity = der_seq(&[&not_before, &not_after]);

    // SubjectPublicKeyInfo
    let spki = der_seq(&[&alg_id, &der_bit_string(key_pair.public_key().as_ref())]);

    // Extensions [3] EXPLICIT SEQUENCE
    // 1. BasicConstraints: critical=true, CA=false (empty SEQUENCE)
    let bc_val = der_tlv(0x04, &der_seq(&[]));
    let bc_ext = der_seq(&[OID_BASIC_CONSTRAINTS, &der_tlv(0x01, &[0xff]), &bc_val]);
    // 2. SubjectAltName: dNSName = "sfs-peer.local"
    let san_dns = der_tlv(0x82, b"sfs-peer.local");
    let san_val = der_tlv(0x04, &der_seq(&[&san_dns]));
    let san_ext = der_seq(&[OID_SAN, &san_val]);
    let extensions = der_tlv(0xa3, &der_seq(&[&bc_ext, &san_ext]));

    let tbs = der_seq(&[
        &version,
        &serial,
        &alg_id,
        &name,
        &validity,
        &name,
        &spki,
        &extensions,
    ]);

    let sig = key_pair.sign(&tbs);
    let cert = der_seq(&[&tbs, &alg_id, &der_bit_string(sig.as_ref())]);
    Ok(cert)
}

type DerTlv<'a> = (u8, &'a [u8], &'a [u8], &'a [u8]);

/// Read one DER TLV element, returning `(tag, full_tlv_slice, value_slice, rest)`.
fn read_der_tlv(input: &[u8]) -> Result<DerTlv<'_>> {
    ensure!(input.len() >= 2, "DER 数据不完整");
    let tag = input[0];
    let first_len = input[1];
    let (header_len, val_len) = if first_len < 0x80 {
        (2usize, first_len as usize)
    } else {
        let count = (first_len & 0x7f) as usize;
        ensure!(
            (1..=4).contains(&count) && input.len() >= 2 + count,
            "DER 长度编码无效"
        );
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | (b as usize);
        }
        (2 + count, len)
    };
    let end = header_len
        .checked_add(val_len)
        .ok_or_else(|| anyhow::anyhow!("DER 长度溢出"))?;
    ensure!(end <= input.len(), "DER 元素超出输入范围");
    Ok((tag, &input[..end], &input[header_len..end], &input[end..]))
}

/// Verify a self-signed Ed25519 X.509 certificate and return its raw 32-byte Ed25519 public key.
pub fn verify_self_signed_ed25519_cert(cert_der: &[u8]) -> Result<[u8; 32]> {
    let (tag, _, cert_body, trailing) = read_der_tlv(cert_der)?;
    ensure!(
        tag == 0x30 && trailing.is_empty(),
        "证书顶层不是有效 SEQUENCE"
    );

    // 1. tbsCertificate
    let (tbs_tag, tbs_full, tbs_body, rest) = read_der_tlv(cert_body)?;
    ensure!(tbs_tag == 0x30, "tbsCertificate 格式无效");
    // 2. signatureAlgorithm
    let (alg_tag, _, alg_body, rest) = read_der_tlv(rest)?;
    ensure!(
        alg_tag == 0x30 && alg_body == OID_ED25519,
        "仅接受 Ed25519 签名证书"
    );
    // 3. signatureValue (BIT STRING: 0x00 + 64 bytes)
    let (sig_tag, _, sig_body, rest) = read_der_tlv(rest)?;
    ensure!(
        sig_tag == 0x03 && rest.is_empty() && sig_body.len() == 65 && sig_body[0] == 0x00,
        "证书签名格式无效"
    );
    let sig_bytes = &sig_body[1..];

    // Walk tbsCertificate fields to reach SubjectPublicKeyInfo:
    // [0] version (optional), serialNumber, signature, issuer, validity, subject, subjectPublicKeyInfo
    let mut cursor = tbs_body;
    if cursor.first() == Some(&0xa0) {
        let (_, _, _, r) = read_der_tlv(cursor)?;
        cursor = r;
    }
    for _ in 0..5 {
        let (_, _, _, r) = read_der_tlv(cursor)?;
        cursor = r;
    }
    let (spki_tag, _, spki_body, _) = read_der_tlv(cursor)?;
    ensure!(spki_tag == 0x30, "证书缺少有效公钥结构");
    let (pk_alg_tag, _, pk_alg_body, rest) = read_der_tlv(spki_body)?;
    ensure!(
        pk_alg_tag == 0x30 && pk_alg_body == OID_ED25519,
        "证书公钥不是 Ed25519"
    );
    let (pk_bit_tag, _, pk_bit_body, rest) = read_der_tlv(rest)?;
    ensure!(
        pk_bit_tag == 0x03 && rest.is_empty() && pk_bit_body.len() == 33 && pk_bit_body[0] == 0x00,
        "Ed25519 公钥长度无效"
    );
    let pubkey: [u8; 32] = pk_bit_body[1..].try_into()?;

    // Verify self-signature over tbsCertificate bytes
    UnparsedPublicKey::new(&ED25519, &pubkey)
        .verify(tbs_full, sig_bytes)
        .map_err(|_| anyhow::anyhow!("对端证书 Ed25519 签名校验失败"))?;

    Ok(pubkey)
}

// --- Persistent peer settings and trusted devices (`peers.json`) ---

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrustedPeer {
    pub device_id: String,
    pub pubkey_b64: String,
    pub name: String,
    pub os: PeerOs,
    pub form: DeviceForm,
    pub last_addrs: Vec<String>,
    pub pinned_dirs: Vec<String>,
    pub recent_dirs: Vec<String>,
    pub last_seen_utc: i64,
}

impl Default for TrustedPeer {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            pubkey_b64: String::new(),
            name: String::new(),
            os: PeerOs::Other,
            form: DeviceForm::Desktop,
            last_addrs: Vec::new(),
            pinned_dirs: Vec::new(),
            recent_dirs: Vec::new(),
            last_seen_utc: 0,
        }
    }
}

impl TrustedPeer {
    pub fn pubkey_bytes(&self) -> Option<[u8; 32]> {
        let raw = B64.decode(&self.pubkey_b64).ok()?;
        raw.try_into().ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerStore {
    pub buffer_mib: u32,
    pub device_name: String,
    pub access_scope: AccessScope,
    pub read_only: bool,
    pub auto_accept_trusted: bool,
    pub trusted: HashMap<String, TrustedPeer>,
}

impl Default for PeerStore {
    fn default() -> Self {
        let host = gethostname::gethostname()
            .to_string_lossy()
            .trim()
            .to_owned();
        let device_name = if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
            if PeerOs::current() == PeerOs::Android {
                "Android 设备".to_owned()
            } else {
                "ShadowFileSync".to_owned()
            }
        } else {
            host
        };
        Self {
            device_name,
            access_scope: AccessScope::FullAccess,
            read_only: false,
            buffer_mib: DEFAULT_BUFFER_MIB,
            auto_accept_trusted: true,
            trusted: HashMap::new(),
        }
    }
}

impl PeerStore {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("peers.json")
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path(data_dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut store: Self = serde_json::from_str(&raw).unwrap_or_default();
        store.buffer_mib = store.buffer_mib.clamp(MIN_BUFFER_MIB, MAX_BUFFER_MIB);
        store
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        fs::create_dir_all(data_dir)?;
        let path = Self::path(data_dir);
        let mut tmp = tempfile::Builder::new()
            .prefix(".peers-")
            .suffix(".tmp")
            .tempfile_in(data_dir)?;
        let json = serde_json::to_vec_pretty(self)?;
        tmp.write_all(&json)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn is_trusted(&self, device_id: &str, pubkey: &[u8; 32]) -> bool {
        self.trusted
            .get(device_id)
            .and_then(TrustedPeer::pubkey_bytes)
            .is_some_and(|saved| &saved == pubkey)
    }

    pub fn trust_peer(
        &mut self,
        device_id: String,
        pubkey: &[u8; 32],
        name: String,
        os: PeerOs,
        addr: Option<String>,
    ) {
        self.trust_peer_with_form(device_id, pubkey, name, os, DeviceForm::Desktop, addr);
    }

    pub fn trust_peer_with_form(
        &mut self,
        device_id: String,
        pubkey: &[u8; 32],
        name: String,
        os: PeerOs,
        form: DeviceForm,
        addr: Option<String>,
    ) {
        let entry = self
            .trusted
            .entry(device_id.clone())
            .or_insert_with(|| TrustedPeer {
                device_id: device_id.clone(),
                ..Default::default()
            });
        entry.pubkey_b64 = B64.encode(pubkey);
        if !name.is_empty() {
            entry.name = name;
        }
        entry.os = os;
        entry.form = if os.is_mobile() && form == DeviceForm::Desktop {
            DeviceForm::Phone
        } else {
            form
        };
        entry.last_seen_utc = chrono::Utc::now().timestamp();
        if let Some(a) = addr {
            entry.last_addrs.retain(|x| x != &a);
            entry.last_addrs.insert(0, a);
            entry.last_addrs.truncate(6);
        }
    }

    pub fn record_recent_dir(&mut self, device_id: &str, dir: &str) {
        if let Some(peer) = self.trusted.get_mut(device_id) {
            peer.recent_dirs.retain(|d| d != dir);
            peer.recent_dirs.insert(0, dir.to_owned());
            peer.recent_dirs.truncate(10);
        }
    }

    pub fn toggle_pinned_dir(&mut self, device_id: &str, dir: &str) -> bool {
        let Some(peer) = self.trusted.get_mut(device_id) else {
            return false;
        };
        if let Some(idx) = peer.pinned_dirs.iter().position(|d| d == dir) {
            peer.pinned_dirs.remove(idx);
            false
        } else {
            peer.pinned_dirs.push(dir.to_owned());
            true
        }
    }

    pub fn display_name(&self, device_id: &str) -> String {
        self.trusted
            .get(device_id)
            .map(|p| p.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| short_id(device_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_builds_and_verifies_ed25519() {
        let id = LocalIdentity::generate_ephemeral().unwrap();
        let extracted = verify_self_signed_ed25519_cert(id.cert_der().as_ref()).unwrap();
        assert_eq!(extracted, id.pubkey);
        assert_eq!(device_id_from_pubkey(&extracted), id.device_id);

        let mut bad = id.cert_der().as_ref().to_vec();
        let last = bad.len() - 1;
        bad[last] ^= 0x01;
        assert!(verify_self_signed_ed25519_cert(&bad).is_err());
    }

    #[test]
    fn identity_and_store_persist_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let id1 = LocalIdentity::load_or_create(dir.path()).unwrap();
        let id2 = LocalIdentity::load_or_create(dir.path()).unwrap();
        assert_eq!(id1.device_id, id2.device_id);
        assert_eq!(id1.pubkey, id2.pubkey);

        let mut store = PeerStore::default();
        store.trust_peer(
            id1.device_id.clone(),
            &id1.pubkey,
            "MyPhone".into(),
            PeerOs::Android,
            Some("192.168.1.5:47621".into()),
        );
        store.record_recent_dir(&id1.device_id, "/storage/emulated/0/DCIM");
        assert!(store.toggle_pinned_dir(&id1.device_id, "/storage/emulated/0/DCIM"));
        store.save(dir.path()).unwrap();

        let loaded = PeerStore::load(dir.path());
        assert!(loaded.is_trusted(&id1.device_id, &id1.pubkey));
        assert_eq!(loaded.display_name(&id1.device_id), "MyPhone");
        assert_eq!(loaded.trusted[&id1.device_id].os, PeerOs::Android);
        assert_eq!(loaded.trusted[&id1.device_id].form, DeviceForm::Phone);
    }

    #[test]
    fn sas_code_is_deterministic_and_formatted() {
        let a = SasCode::from_exporter_bytes(&[0x12; 32]);
        let b = SasCode::from_exporter_bytes(&[0x12; 32]);
        assert_eq!(a, b);
        assert_eq!(a.digits.len(), 7);
        assert_eq!(&a.digits[3..4], " ");
        assert!(a.colors.iter().all(|&c| c < 8));
    }
}
