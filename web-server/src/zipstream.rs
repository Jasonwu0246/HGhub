//! 边读边发的 ZIP（仅存储、不压缩）：把服务器上已封装好的各集 MP4 原样装进一个 zip 发给浏览器，
//! 服务器不必先在磁盘上生成整个 zip。每个文件的大小与 CRC32 事先算好，因此可以给出准确的
//! Content-Length，iPhone「文件」解压时也能校验完整性。
//!
//! 不使用 ZIP64：单个文件与整个 zip 都须小于 4GB（超出时在任务完成前就会报错，请分批下载）。

use axum::body::{Body, Bytes};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::io::AsyncReadExt;

pub const LIMIT: u64 = 0xFFFF_FFFF - 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    /// zip 内的路径（UTF-8），例如「剧名/剧名 第01集.mp4」
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub crc: u32,
}

/// 整个 zip 的字节数（与 stream() 实际发送的完全一致）
pub fn total_size(entries: &[Entry]) -> u64 {
    let local: u64 = entries.iter().map(|e| 30 + e.name.len() as u64 + e.size).sum();
    let central: u64 = entries.iter().map(|e| 46 + e.name.len() as u64).sum();
    local + central + 22
}

/// 算一个文件的 CRC32（在阻塞线程里读，避免卡住异步运行时）
pub async fn crc32_of(path: PathBuf) -> Result<(u64, u32), String> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
        let mut h = crc32fast::Hasher::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut n_total = 0u64;
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            n_total += n as u64;
        }
        Ok((n_total, h.finalize()))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn dos_datetime() -> (u16, u16) {
    let t = time::OffsetDateTime::now_utc();
    let date = (((t.year() - 1980).clamp(0, 127) as u16) << 9) | ((t.month() as u16) << 5) | t.day() as u16;
    let tm = ((t.hour() as u16) << 11) | ((t.minute() as u16) << 5) | (t.second() as u16 / 2);
    (tm, date)
}

fn local_header(e: &Entry, tm: u16, date: u16) -> Vec<u8> {
    let mut h = Vec::with_capacity(30 + e.name.len());
    h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    h.extend_from_slice(&20u16.to_le_bytes()); // version needed
    h.extend_from_slice(&0x0800u16.to_le_bytes()); // 文件名为 UTF-8
    h.extend_from_slice(&0u16.to_le_bytes()); // 存储，不压缩
    h.extend_from_slice(&tm.to_le_bytes());
    h.extend_from_slice(&date.to_le_bytes());
    h.extend_from_slice(&e.crc.to_le_bytes());
    h.extend_from_slice(&(e.size as u32).to_le_bytes());
    h.extend_from_slice(&(e.size as u32).to_le_bytes());
    h.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes());
    h.extend_from_slice(e.name.as_bytes());
    h
}

fn central_header(e: &Entry, offset: u64, tm: u16, date: u16) -> Vec<u8> {
    let mut h = Vec::with_capacity(46 + e.name.len());
    h.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    h.extend_from_slice(&0x0314u16.to_le_bytes()); // made by: Unix, 2.0
    h.extend_from_slice(&20u16.to_le_bytes());
    h.extend_from_slice(&0x0800u16.to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes());
    h.extend_from_slice(&tm.to_le_bytes());
    h.extend_from_slice(&date.to_le_bytes());
    h.extend_from_slice(&e.crc.to_le_bytes());
    h.extend_from_slice(&(e.size as u32).to_le_bytes());
    h.extend_from_slice(&(e.size as u32).to_le_bytes());
    h.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes()); // extra
    h.extend_from_slice(&0u16.to_le_bytes()); // comment
    h.extend_from_slice(&0u16.to_le_bytes()); // disk
    h.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
    h.extend_from_slice(&((0o100644u32) << 16).to_le_bytes()); // -rw-r--r--
    h.extend_from_slice(&(offset as u32).to_le_bytes());
    h.extend_from_slice(e.name.as_bytes());
    h
}

/// 生成 zip 字节流
pub fn stream(entries: Vec<Entry>) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    tokio::spawn(async move {
        let (tm, date) = dos_datetime();
        let mut offset: u64 = 0;
        let mut offsets = Vec::with_capacity(entries.len());
        for e in &entries {
            offsets.push(offset);
            let h = local_header(e, tm, date);
            offset += h.len() as u64;
            if tx.send(Ok(Bytes::from(h))).await.is_err() {
                return;
            }
            let mut f = match tokio::fs::File::open(&e.path).await {
                Ok(f) => f,
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
            };
            let mut left = e.size;
            while left > 0 {
                let mut buf = vec![0u8; (256 * 1024).min(left as usize)];
                match f.read_exact(&mut buf).await {
                    Ok(_) => {}
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                }
                left -= buf.len() as u64;
                offset += buf.len() as u64;
                if tx.send(Ok(Bytes::from(buf))).await.is_err() {
                    return;
                }
            }
        }
        let cd_start = offset;
        let mut cd = Vec::new();
        for (e, off) in entries.iter().zip(&offsets) {
            cd.extend_from_slice(&central_header(e, *off, tm, date));
        }
        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        end.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        end.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        end.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        end.extend_from_slice(&(cd_start as u32).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&end);
        let _ = tx.send(Ok(Bytes::from(cd))).await;
    });
    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
}
