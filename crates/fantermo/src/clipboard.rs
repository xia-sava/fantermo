//! Windows のクリップボードの文字列と画像。

use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
                RegisterClipboardFormatW, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT},
        },
    },
    core::w,
};

/// クリップボードを開くのを、合わせて何回まで試すか（最初の 1 回を含む）。ほかのアプリが
/// 短い間だけ開いているところに当たっても、失敗にしないため。
const OPEN_ATTEMPTS: u32 = 5;

/// クリップボードを開くのをやり直すまでの待ち。
const OPEN_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// `attempt` を成功するまで、合わせて最大 `attempts` 回（最初の 1 回を含む）試す。`attempts` が 0 でも
/// 1 回は試す。失敗するたびに `interval` 待ち、最後の失敗は返す。
fn retry<T, E>(
    attempts: u32,
    interval: Duration,
    mut attempt: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut tried = 1;
    loop {
        match attempt() {
            Err(_) if tried < attempts => {
                tried += 1;
                std::thread::sleep(interval);
            }
            result => return result,
        }
    }
}

/// クリップボードを開いている間だけ生きる。破棄すると閉じる。
struct OpenedClipboard;

impl OpenedClipboard {
    /// 開く。ほかのアプリが開いていて失敗したら、合わせて [`OPEN_ATTEMPTS`] 回まで試す。
    fn open(owner: HWND) -> windows::core::Result<Self> {
        retry(OPEN_ATTEMPTS, OPEN_RETRY_INTERVAL, || {
            // SAFETY: owner は呼び出し元の有効なウィンドウ。閉じるのは Drop で一度だけ。
            unsafe { OpenClipboard(Some(owner)) }
        })?;
        Ok(Self)
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: open で開いたクリップボードを閉じる。
        if let Err(e) = unsafe { CloseClipboard() } {
            tracing::warn!("failed to close the clipboard: {e}");
        }
    }
}

/// e2e テストが OS のクリップボードの代わりに使うファイル。テストは利用者のクリップボードを変えない。
#[cfg(feature = "e2e")]
mod stand_in {
    use std::{io::ErrorKind, path::PathBuf};

    use windows::{Win32::Foundation::E_FAIL, core::Error};

    /// 代わりに使うファイルを指定する環境変数。
    const FILE_ENV: &str = "FANTERMO_E2E_CLIPBOARD_FILE";

    pub fn file() -> Option<PathBuf> {
        std::env::var_os(FILE_ENV).map(PathBuf::from)
    }

    fn error(e: &std::io::Error) -> Error {
        Error::new(E_FAIL, e.to_string())
    }

    pub fn read(file: &PathBuf) -> windows::core::Result<Option<String>> {
        match std::fs::read_to_string(file) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(error(&e)),
        }
    }

    pub fn write(file: &PathBuf, text: &str) -> windows::core::Result<()> {
        std::fs::write(file, text).map_err(|e| error(&e))
    }

    pub fn clear(file: &PathBuf) -> windows::core::Result<()> {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(error(&e)),
            _ => Ok(()),
        }
    }
}

/// クリップボードを `text` で置き換える。
pub fn set_text(owner: HWND, text: &str) -> windows::core::Result<()> {
    #[cfg(feature = "e2e")]
    if let Some(file) = stand_in::file() {
        return stand_in::write(&file, text);
    }
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * size_of::<u16>();

    // SAFETY: 動かせるメモリを確保するだけ。所有権は SetClipboardData が成功すれば Windows に移る。
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes)? };
    // SAFETY: memory は直前に確保した bytes バイトの領域。
    let locked = unsafe { GlobalLock(memory) };
    if locked.is_null() {
        free(memory);
        return Err(windows::core::Error::from_thread());
    }
    // SAFETY: locked は bytes バイト書き込め、units と重ならない。
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr(), locked.cast::<u16>(), units.len());
        _ = GlobalUnlock(memory);
    }

    let opened = OpenedClipboard::open(owner);
    let result = opened.and_then(|_clipboard| {
        // SAFETY: クリップボードは開いていて、memory は終端付きの UTF-16 を持つ。
        unsafe {
            EmptyClipboard()?;
            SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0)))?;
        }
        Ok(())
    });
    if result.is_err() {
        // 渡せなかったので、自分で解放する。
        free(memory);
    }
    result
}

/// クリップボードを空にする。
pub fn clear(owner: HWND) -> windows::core::Result<()> {
    #[cfg(feature = "e2e")]
    if let Some(file) = stand_in::file() {
        return stand_in::clear(&file);
    }
    let _clipboard = OpenedClipboard::open(owner)?;
    // SAFETY: クリップボードは開いている。
    unsafe { EmptyClipboard() }
}

/// クリップボードの文字列。文字列がなければ `None`。
pub fn text(owner: HWND) -> windows::core::Result<Option<String>> {
    #[cfg(feature = "e2e")]
    if let Some(file) = stand_in::file() {
        return stand_in::read(&file);
    }
    let _clipboard = OpenedClipboard::open(owner)?;
    // SAFETY: クリップボードは開いている。返るハンドルはクリップボードが持ち、閉じるまで有効。
    let Ok(handle) = (unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }) else {
        return Ok(None);
    };
    let memory = HGLOBAL(handle.0);
    // SAFETY: memory はクリップボードの文字列の領域。
    let locked = unsafe { GlobalLock(memory) };
    if locked.is_null() {
        return Ok(None);
    }
    // SAFETY: Lock できたので、GlobalSize バイトを読める。読み終えたら Unlock する。
    let text = unsafe {
        let capacity = GlobalSize(memory) / size_of::<u16>();
        let units = std::slice::from_raw_parts(locked.cast::<u16>(), capacity);
        let length = units.iter().position(|&unit| unit == 0).unwrap_or(capacity);
        let text = String::from_utf16_lossy(&units[..length]);
        _ = GlobalUnlock(memory);
        text
    };
    Ok(Some(text))
}

/// クリップボードの画像。
#[derive(Debug)]
pub enum Image {
    /// 登録された `PNG` の形式の中身。
    Png(Vec<u8>),
    /// `CF_DIBV5` か `CF_DIB` の中身（`BITMAPINFOHEADER` 以降のヘッダー、色のテーブル、ピクセル）。
    Dib(Vec<u8>),
}

/// クリップボードの中身のバイト列を、その形式の [`Image`] にする関数。
type MakeImage = fn(Vec<u8>) -> Image;

/// クリップボードの画像。`PNG`、`CF_DIBV5`、`CF_DIB` の順に、ある形式を読んで `accept` に渡し、最初に
/// 受け入れられたものを返す。`max_bytes` を超える中身は写さずに飛ばす。受け入れられるものがなければ `None`。
pub fn image(
    owner: HWND,
    max_bytes: usize,
    mut accept: impl FnMut(&Image) -> bool,
) -> windows::core::Result<Option<Image>> {
    // e2e テストの代わりのファイルは文字列だけを持つ。
    #[cfg(feature = "e2e")]
    if stand_in::file().is_some() {
        return Ok(None);
    }
    // SAFETY: 終端付きの定数の名前を渡すだけ。
    let png_format = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    if png_format == 0 {
        tracing::warn!(
            "failed to register the PNG clipboard format: {}",
            windows::core::Error::from_thread()
        );
    }
    let candidates: [(u32, &str, MakeImage); 3] = [
        (png_format, "PNG", Image::Png),
        (u32::from(CF_DIBV5.0), "CF_DIBV5", Image::Dib),
        (u32::from(CF_DIB.0), "CF_DIB", Image::Dib),
    ];
    let clipboard = OpenedClipboard::open(owner)?;
    for (format, name, image) in candidates {
        if format == 0 {
            continue;
        }
        let Some(bytes) = bytes(&clipboard, format, name, max_bytes) else {
            continue;
        };
        let image = image(bytes);
        if accept(&image) {
            tracing::debug!("pasting the clipboard image in {name}");
            return Ok(Some(image));
        }
    }
    Ok(None)
}

/// 開いているクリップボード `_clipboard` の、形式 `format`（名前 `name`）の中身。ないとき、空のとき、
/// `max_bytes` を超えるときは `None`。
fn bytes(
    _clipboard: &OpenedClipboard,
    format: u32,
    name: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    // SAFETY: クリップボードは開いている。返るハンドルはクリップボードが持ち、閉じるまで有効。
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    let memory = HGLOBAL(handle.0);
    // SAFETY: memory はクリップボードの中身の領域。大きさを読むだけ。
    let size = unsafe { GlobalSize(memory) };
    if size == 0 {
        return None;
    }
    if size > max_bytes {
        tracing::warn!("the clipboard {name} is {size} bytes, over {max_bytes} bytes");
        return None;
    }
    // SAFETY: memory はクリップボードの中身の領域。
    let locked = unsafe { GlobalLock(memory) };
    if locked.is_null() {
        return None;
    }
    // SAFETY: Lock できたので、size バイトを読める。読み終えたら Unlock する。
    let bytes = unsafe {
        let bytes = std::slice::from_raw_parts(locked.cast::<u8>(), size).to_vec();
        _ = GlobalUnlock(memory);
        bytes
    };
    Some(bytes)
}

fn free(memory: HGLOBAL) {
    // SAFETY: memory は GlobalAlloc で確保し、まだ誰にも渡していない。
    if let Err(e) = unsafe { GlobalFree(Some(memory)) } {
        tracing::warn!("failed to free clipboard memory: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_stops_at_the_first_success() {
        let mut calls = 0;
        let result = retry(5, Duration::ZERO, || {
            calls += 1;
            if calls < 3 { Err("busy") } else { Ok(calls) }
        });
        assert_eq!(result, Ok(3));
    }

    #[test]
    fn retry_gives_up_after_the_attempts_and_returns_the_last_error() {
        let mut calls = 0;
        let result: Result<(), u32> = retry(5, Duration::ZERO, || {
            calls += 1;
            Err(calls)
        });
        assert_eq!(result, Err(5));
    }
}
