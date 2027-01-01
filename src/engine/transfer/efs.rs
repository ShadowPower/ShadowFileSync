//! Preserve EFS recipients on the empty encrypted stage when copying
//! permissions. Resolve only public certificates by their Windows EFS hash.
//! Do not export private keys or alter system recovery-agent policy.
use super::*;
use std::{
    collections::BTreeSet,
    io::Error,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    ptr,
};
use windows_sys::Win32::{Security::Cryptography::*, Storage::FileSystem::*};

struct Users(*mut ENCRYPTION_CERTIFICATE_HASH_LIST);
impl Drop for Users {
    fn drop(&mut self) {
        unsafe { FreeEncryptionCertificateHashList(self.0) }
    }
}
fn check(code: u32) -> Result<()> {
    if code != 0 {
        return Err(Error::from_raw_os_error(code as i32).into());
    }
    Ok(())
}

impl Users {
    fn read(path: &[u16]) -> Result<Self> {
        let mut users = ptr::null_mut();
        // The EFS provider owns all nested pointers until Free...List.
        check(unsafe { QueryUsersOnEncryptedFile(path.as_ptr(), &mut users) })
            .context("无法读取 EFS 文件授权列表")?;
        ensure!(!users.is_null(), "缺少 EFS 文件授权列表");
        Ok(Self(users))
    }

    fn entries(&self) -> Result<Vec<(&[u8], &ENCRYPTION_CERTIFICATE_HASH)>> {
        let list = unsafe { &*self.0 };
        ensure!(
            !list.pUsers.is_null() && (1..=65536).contains(&list.nCert_Hash),
            "EFS 授权列表无效"
        );
        let users = unsafe { std::slice::from_raw_parts(list.pUsers, list.nCert_Hash as usize) };
        users
            .iter()
            .map(|&user| {
                let cert = unsafe { user.as_ref() }.context("缺少 EFS 授权项")?;
                let hash = unsafe { cert.pHash.as_ref() }.context("缺少 EFS 证书指纹")?;
                ensure!(
                    hash.cbData == 20 && !hash.pbData.is_null(),
                    "不支持的 EFS 证书指纹"
                );
                Ok((unsafe { std::slice::from_raw_parts(hash.pbData, 20) }, cert))
            })
            .collect()
    }
    fn hashes(&self) -> Result<BTreeSet<Vec<u8>>> {
        Ok(self
            .entries()?
            .into_iter()
            .map(|(hash, _)| hash.to_vec())
            .collect())
    }
}

fn grant(path: &[u16], user: &ENCRYPTION_CERTIFICATE_HASH) -> Result<()> {
    for store in ["MY", "AddressBook", "TrustedPeople"] {
        let name: Vec<_> = store.encode_utf16().chain([0]).collect();
        // CERT_FIND_HASH takes a CRYPT_HASH_BLOB. Build it explicitly
        // rather than relying on layout equivalence with EFS_HASH_BLOB.
        let hash = unsafe { *user.pHash };
        let blob = CRYPT_INTEGER_BLOB {
            cbData: hash.cbData,
            pbData: hash.pbData,
        };
        let store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                0,
                0,
                CERT_SYSTEM_STORE_CURRENT_USER
                    | CERT_STORE_OPEN_EXISTING_FLAG
                    | CERT_STORE_READONLY_FLAG,
                name.as_ptr().cast(),
            )
        };
        if store.is_null() {
            continue;
        }
        let context = unsafe {
            CertFindCertificateInStore(
                store,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                0,
                CERT_FIND_HASH,
                (&raw const blob).cast(),
                ptr::null(),
            )
        };
        // Closing the store with flags=0 keeps outstanding contexts valid.
        unsafe {
            CertCloseStore(store, 0);
        }
        let Some(cert) = (unsafe { context.as_ref() }) else {
            continue;
        };
        let mut encoded = EFS_CERTIFICATE_BLOB {
            dwCertEncodingType: cert.dwCertEncodingType,
            cbData: cert.cbCertEncoded,
            pbData: cert.pbCertEncoded,
        };
        let mut recipient = ENCRYPTION_CERTIFICATE {
            cbTotalLength: size_of::<ENCRYPTION_CERTIFICATE>() as u32,
            pUserSid: user.pUserSid,
            pCertBlob: &raw mut encoded,
        };
        let mut entry = &raw mut recipient;
        let list = ENCRYPTION_CERTIFICATE_LIST {
            nUsers: 1,
            pUsers: &raw mut entry,
        };
        let result = unsafe { AddUsersToEncryptedFile(path.as_ptr(), &list) };
        unsafe {
            CertFreeCertificateContext(context);
        }
        return check(result).context("无法将 EFS 授权添加到加密暂存文件");
    }
    bail!("本机证书库缺少源文件授权用户的 EFS 公钥证书，已停止复制")
}

pub(super) fn copy_users(
    src: &Path,
    input: &File,
    input_meta: &Metadata,
    tmp: &tempfile::NamedTempFile,
) -> Result<()> {
    if input_meta.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED == 0 {
        return Ok(());
    }
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let source = wide(src);
    let dest = wide(tmp.path());
    let verify = || -> Result<()> {
        for (path, file) in [(src, input), (tmp.path(), tmp.as_file())] {
            ensure!(
                !special(&fs::symlink_metadata(path)?)
                    && same_file::Handle::from_path(path)?
                        == same_file::Handle::from_file(file.try_clone()?)?,
                "迁移 EFS 授权时文件已替换"
            );
        }
        Ok(())
    };
    verify()?;
    let users = Users::read(&source)?;
    let wanted = users.hashes()?;
    let mut expected = Users::read(&dest)?.hashes()?;
    for (hash, user) in users.entries()? {
        if expected.insert(hash.to_vec()) {
            verify()?;
            grant(&dest, user)?;
        }
    }
    verify()?;
    ensure!(
        Users::read(&source)?.hashes()? == wanted && Users::read(&dest)?.hashes()? == expected,
        "EFS 授权列表已改变或写入不完整"
    );
    Ok(())
}
