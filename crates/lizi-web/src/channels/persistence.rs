use anyhow::{anyhow, Result};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

use super::{ChannelData, ReceiptStatus};

pub(super) fn load(path: &Path) -> Result<ChannelData> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ChannelData::default());
        }
        Err(_) => return Err(anyhow!("无法读取本机消息渠道记录")),
    };
    let plaintext = unprotect(&bytes)?;
    let mut data: ChannelData =
        serde_json::from_slice(&plaintext).map_err(|_| anyhow!("消息渠道记录格式无效"))?;
    if data.version != 1 {
        return Err(anyhow!("消息渠道记录版本不受支持"));
    }
    // A crash between sending and recording the response can leave an unresolved
    // delivery. Do not resend it on restart.
    let mut interrupted = false;
    for receipt in &mut data.receipts {
        if receipt.status == ReceiptStatus::Pending {
            receipt.status = ReceiptStatus::Unknown;
            receipt.code = Some("interrupted".into());
            receipt.updated_at = super::now_ms();
            interrupted = true;
        }
    }
    if interrupted {
        save(path, &data)?;
    }
    Ok(data)
}

pub(super) fn save(path: &Path, data: &ChannelData) -> Result<()> {
    let bytes = serde_json::to_vec(data).map_err(|_| anyhow!("无法编码消息渠道记录"))?;
    let protected = protect(&bytes)?;
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".{}.tmp", lizi_protocol::new_id("write")));
    let temporary = std::path::PathBuf::from(temporary);
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&protected)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(anyhow!("无法保存本机消息渠道记录"));
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn protect(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(bytes.to_vec())
}

#[cfg(not(windows))]
pub(super) fn unprotect(bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(bytes.to_vec())
}

// DPAPI binds the file to the current Windows account. No command-line secret,
// machine-wide key, prompt, or external service is required.
#[cfg(windows)]
fn dpapi(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes
            .len()
            .try_into()
            .map_err(|_| anyhow!("消息渠道记录过大"))?,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 || output.pbData.is_null() {
        return Err(anyhow!("当前 Windows 账户无法解锁或保护消息渠道记录"));
    }
    let result = unsafe {
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        result
    };
    Ok(result)
}

#[cfg(windows)]
pub(super) fn protect(bytes: &[u8]) -> Result<Vec<u8>> {
    dpapi(bytes, true)
}

#[cfg(windows)]
pub(super) fn unprotect(bytes: &[u8]) -> Result<Vec<u8>> {
    dpapi(bytes, false)
}
