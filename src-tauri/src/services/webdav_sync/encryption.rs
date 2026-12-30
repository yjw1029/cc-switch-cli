//! Desktop WebDAV v2. Hashes in the manifest cover plaintext. Each object
//! has its own authenticated header, salt, nonce and AES-GCM authentication tag.
use crate::error::AppError;
use crate::services::sync_protocol::{
    sha256_hex, validate_manifest_compat, validate_plaintext_upload, LocalSnapshot, RemoteSnapshot,
    SyncManifest,
};
use ring::{
    aead, hmac, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{json, Value};
use std::{fs::OpenOptions, io::Read, num::NonZeroU32, path::PathBuf};

const MAGIC: &[u8] = b"CCSWITCH ENC v2";
const CHECK: &[u8] = b"cc-switch-sync-key-check-v2";
const AAD_LEN: usize = MAGIC.len() + 16;
pub(super) const OVERHEAD: usize = AAD_LEN + 12 + 16;
const BAD_KEY: &str = "WebDAV v2: incorrect key, unsupported format or damaged encrypted data";

pub(super) struct Key(String);

fn fail() -> AppError {
    AppError::Config(BAD_KEY.into())
}

fn load() -> Result<Option<Key>, AppError> {
    let explicit = std::env::var_os("CC_SWITCH_WEBDAV_KEY_FILE");
    let path = explicit
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::get_app_config_dir().join("webdav.key"));
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(None)
        }
        Err(e) => return Err(AppError::io(&path, e)),
        Ok(file) => file,
    };
    let metadata = file.metadata().map_err(|e| AppError::io(&path, e))?;
    if !metadata.is_file() || metadata.len() > 16384 {
        return Err(fail());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(AppError::Config(
                "WebDAV key file must be private and owned by this user (chmod 600)".into(),
            ));
        }
    }
    let mut contents = String::new();
    file.take(16385)
        .read_to_string(&mut contents)
        .map_err(|e| AppError::io(&path, e))?;
    if contents.len() > 16384 || contents.trim().is_empty() {
        return Err(fail());
    }
    Ok(Some(Key(contents.trim().to_owned())))
}

pub(super) fn upload_key(remote: Option<&RemoteSnapshot>) -> Result<Option<Key>, AppError> {
    let key = load()?;
    if let Some(key) = &key {
        if let Some(snapshot) = remote {
            validate_manifest_compat(&snapshot.manifest, snapshot.layout)?;
            if let Some(meta) = &snapshot.manifest.encryption {
                key.verify(meta)?;
            }
        }
    } else {
        validate_plaintext_upload("webdavSync", remote)?;
    }
    Ok(key)
}

pub(super) fn download_key(meta: Option<&Value>) -> Result<Option<Key>, AppError> {
    let key = load()?;
    match (&key, meta) {
        (Some(key), Some(meta)) => key.verify(meta)?,
        (None, Some(_)) => {
            return Err(AppError::Config(
                "Encrypted WebDAV snapshot: configure a private webdav.key before restoring".into(),
            ))
        }
        (Some(_), None) => {
            return Err(AppError::Config(
                "Refusing a plaintext WebDAV restore while a local encryption key is configured"
                    .into(),
            ))
        }
        (None, None) => {}
    }
    Ok(key)
}

fn random<const N: usize>() -> Result<[u8; N], AppError> {
    let mut out = [0; N];
    SystemRandom::new().fill(&mut out).map_err(|_| fail())?;
    Ok(out)
}

fn decode<const N: usize>(value: &Value) -> Result<[u8; N], AppError> {
    let text = value.as_str().ok_or_else(fail)?;
    if text.len() != 2 * N || !text.is_ascii() {
        return Err(fail());
    }
    let mut out = [0; N];
    for (idx, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[idx * 2..idx * 2 + 2], 16).map_err(|_| fail())?;
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|v| format!("{v:02x}")).collect()
}

impl Key {
    fn derive(&self, salt: &[u8]) -> [u8; 32] {
        let mut derived = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(600_000).unwrap(),
            salt,
            self.0.as_bytes(),
            &mut derived,
        );
        derived
    }

    fn check_key(&self, salt: &[u8]) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.derive(salt))
    }

    fn verify(&self, meta: &Value) -> Result<(), AppError> {
        if meta["version"].as_u64() != Some(2) {
            return Err(fail());
        }
        let salt = decode::<16>(&meta["salt"])?;
        let tag = decode::<32>(&meta["keyCheck"])?;
        hmac::verify(&self.check_key(&salt), CHECK, &tag).map_err(|_| fail())
    }

    fn cipher(&self, salt: &[u8]) -> Result<aead::LessSafeKey, AppError> {
        let raw =
            aead::UnboundKey::new(&aead::AES_256_GCM, &self.derive(salt)).map_err(|_| fail())?;
        Ok(aead::LessSafeKey::new(raw))
    }

    pub(super) fn seal(&self, mut data: Vec<u8>) -> Result<Vec<u8>, AppError> {
        let salt = random::<16>()?;
        let nonce = random::<12>()?;
        let mut buf = Vec::with_capacity(OVERHEAD + data.len());
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&salt);
        self.cipher(&salt)?
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(&buf),
                &mut data,
            )
            .map_err(|_| fail())?;
        buf.extend_from_slice(&nonce);
        buf.extend(data);
        Ok(buf)
    }

    pub(super) fn open(&self, mut data: Vec<u8>) -> Result<Vec<u8>, AppError> {
        if data.len() < OVERHEAD || !data.starts_with(MAGIC) {
            return Err(fail());
        }
        let (header, rest) = data.split_at_mut(AAD_LEN);
        let (nonce, encrypted) = rest.split_at_mut(12);
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| fail())?;
        let n = self
            .cipher(&header[MAGIC.len()..])?
            .open_in_place(nonce, aead::Aad::from(&*header), encrypted)
            .map_err(|_| fail())?
            .len();
        data.copy_within(AAD_LEN + 12..AAD_LEN + 12 + n, 0);
        data.truncate(n);
        Ok(data)
    }

    pub(super) fn seal_snapshot(&self, snapshot: &mut LocalSnapshot) -> Result<(), AppError> {
        let mut manifest: SyncManifest = serde_json::from_slice(&snapshot.manifest_bytes)
            .map_err(|e| AppError::json("manifest.json", e))?;
        let salt = random::<16>()?;
        let check = hmac::sign(&self.check_key(&salt), CHECK);
        manifest.encryption =
            Some(json!({"version":2,"salt":hex(&salt),"keyCheck":hex(check.as_ref())}));
        snapshot.db_sql = self.seal(std::mem::take(&mut snapshot.db_sql))?;
        snapshot.skills_zip = self.seal(std::mem::take(&mut snapshot.skills_zip))?;
        snapshot.manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|source| AppError::JsonSerialize { source })?;
        snapshot.manifest_hash = sha256_hex(&snapshot.manifest_bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_artifact_has_fresh_entropy_and_rejects_changes() {
        let key = Key("synthetic test passphrase".into());
        let msg = b"example";
        let first = key.seal(msg.to_vec()).unwrap();
        let mut second = key.seal(msg.to_vec()).unwrap();
        assert_ne!(first, second);
        assert_eq!(key.open(first).unwrap(), msg);
        *second.last_mut().unwrap() ^= 1;
        assert!(key.open(second).is_err());
        assert!(key.open(vec![0; OVERHEAD - 1]).is_err());
    }
}
