//! 貼り付けで、クリップボードに文字列がなく画像があるときに書き出す PNG のファイル。
//!
//! Claude Code などのアプリは、貼り付けられた画像のファイルのパスを添付として扱う。画像を一時フォルダの
//! `fantermo\paste\` に PNG で保存し、そのパスをタブの接続方式に合わせた形で貼り付ける。保存したファイルは、
//! 新しいプロセスとして起動したときに別のスレッドで、更新から 24 時間を過ぎたものを消す。

use std::{
    fmt,
    fs::OpenOptions,
    io::{self, Cursor, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use fantermo_core::config::{BackendKind, wsl_path};
use windows::Win32::{
    Graphics::Gdi::{BI_BITFIELDS, BI_RGB},
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
};

use crate::{
    clipboard::Image,
    image_decoder::{MAX_SOURCE_PIXELS, exceeds_source_pixel_limit},
};

/// 一時フォルダの下の、保存先のフォルダ（`fantermo\paste`）。
const FOLDER: [&str; 2] = ["fantermo", "paste"];

/// 保存するファイルの名前の頭。
const FILE_PREFIX: &str = "pasted-image";

/// 保存するファイルの拡張子。
const FILE_EXTENSION: &str = "png";

/// 同じ名前のファイルがあったときに、名前を変えて作り直す回数の上限。
const MAX_NAME_ATTEMPTS: u32 = 100;

/// 起動したときに消す、保存したファイルの古さ（最後に更新してからの時間）。
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// 引用符で囲まずに貼るパスに使ってよい、英数字のほかの文字。
const UNQUOTED_PUNCTUATION: &str = r"\/:._-";

/// `BITMAPINFOHEADER` のバイト数。これより短いヘッダーは読まない。
const INFO_HEADER_SIZE: usize = 40;

/// 赤・緑・青のマスクを持つヘッダー（`BITMAPV2INFOHEADER` 以降）のバイト数。
const HEADER_SIZE_WITH_COLOR_MASKS: usize = 52;

/// アルファのマスクも持つヘッダー（`BITMAPV3INFOHEADER` 以降）のバイト数。
const HEADER_SIZE_WITH_ALPHA_MASK: usize = 56;

/// マスク一つのバイト数。
const MASK_BYTES: usize = 4;

/// `BITMAPINFOHEADER` の `BI_BITFIELDS` で、ヘッダーのあとに続く赤・緑・青のマスクのバイト数。
const TRAILING_MASKS_SIZE: usize = 3 * MASK_BYTES;

/// 色のテーブルの一つ分（`RGBQUAD`）のバイト数。
const COLOR_TABLE_ENTRY_SIZE: usize = 4;

/// 読める 1 ピクセルのビット数。
const BITS_24: u16 = 24;
const BITS_32: u16 = 32;

/// 書き出す 1 ピクセルのバイト数（RGBA）。
const RGBA_BYTES: usize = 4;

/// 不透明のアルファ。
const OPAQUE: u8 = u8::MAX;

/// クリップボードから写す画像のバイト数の上限で、ヘッダーと色のテーブルのための余裕。
const CLIPBOARD_BYTES_MARGIN: usize = 1024 * 1024;

/// クリップボードから写す画像のバイト数の上限。大きさの上限の画像の 32 ビットのピクセルに、ヘッダーなどの
/// 余裕を足したもの。超えるものは写さずに断る。
pub const MAX_CLIPBOARD_BYTES: usize =
    MAX_SOURCE_PIXELS as usize * (BITS_32 / 8) as usize + CLIPBOARD_BYTES_MARGIN;

/// 画像を PNG にできなかったわけ。
#[derive(Debug)]
pub enum ImageError {
    /// 中身が壊れている。何が足りないか。
    Malformed(&'static str),
    /// 扱えない形式。
    Unsupported(String),
    /// 大きさが [`MAX_SOURCE_PIXELS`] を超える。
    TooLarge { width: u32, height: u32 },
    /// PNG を読めない。
    Decode(png::DecodingError),
    /// PNG を書けない。
    Encode(png::EncodingError),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(what) => write!(f, "the bitmap is malformed: {what}"),
            Self::Unsupported(what) => write!(f, "the bitmap is unsupported: {what}"),
            Self::TooLarge { width, height } => write!(
                f,
                "the image is {width}x{height}, over {MAX_SOURCE_PIXELS} pixels"
            ),
            Self::Decode(e) => write!(f, "cannot read the PNG: {e}"),
            Self::Encode(e) => write!(f, "cannot write the PNG: {e}"),
        }
    }
}

impl std::error::Error for ImageError {}

/// クリップボードの画像 `image` を PNG にできるか（壊れていない、扱える形式で、大きさが上限を超えない）を、
/// ヘッダーだけを読んで調べる。
pub fn check(image: &Image) -> Result<(), ImageError> {
    match image {
        Image::Png(bytes) => check_png(bytes),
        Image::Dib(bytes) => read_dib_layout(bytes).map(drop),
    }
}

/// クリップボードの画像 `image` の PNG のバイト列。PNG ならそのまま、DIB なら PNG にする。
pub fn to_png(image: Image) -> Result<Vec<u8>, ImageError> {
    match image {
        Image::Png(bytes) => {
            check_png(&bytes)?;
            Ok(bytes)
        }
        Image::Dib(bytes) => dib_to_png(&bytes),
    }
}

/// `bytes` が PNG として読め、大きさが上限を超えないかを、ヘッダーだけを読んで調べる。
fn check_png(bytes: &[u8]) -> Result<(), ImageError> {
    let reader = png::Decoder::new(Cursor::new(bytes))
        .read_info()
        .map_err(ImageError::Decode)?;
    let info = reader.info();
    if exceeds_source_pixel_limit(info.width, info.height) {
        return Err(ImageError::TooLarge {
            width: info.width,
            height: info.height,
        });
    }
    Ok(())
}

/// 行の間を詰めた RGBA の画像。
#[derive(Debug, PartialEq, Eq)]
struct Rgba {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// DIB（`CF_DIB` か `CF_DIBV5` の中身）を PNG にする。
fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, ImageError> {
    let image = dib_to_rgba(dib)?;
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // ウィンドウのスレッドで書くので、圧縮の率より速さを取る。
    encoder.set_compression(png::Compression::Fast);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&image.pixels))
        .map_err(ImageError::Encode)?;
    Ok(bytes)
}

/// `BI_BITFIELDS` の色ごとのマスク。
#[derive(Clone, Copy, Debug)]
struct Masks {
    red: u32,
    green: u32,
    blue: u32,
    /// アルファのマスク。0 ならアルファを持たない。
    alpha: u32,
}

/// DIB のヘッダーから読んだこと。
#[derive(Debug)]
struct DibLayout {
    width: u32,
    height: u32,
    /// 行が上から並ぶ（高さが負）。
    top_down: bool,
    bit_count: u16,
    /// `BI_BITFIELDS` のマスク。`BI_RGB` なら `None`。
    masks: Option<Masks>,
    /// 1 行のバイト数（4 バイトの境界に揃える）。
    stride: usize,
    /// ピクセルの始まりの位置。ピクセルが最後まであることは [`read_dib_layout`] が確認する。
    pixel_offset: usize,
}

impl Masks {
    /// 赤・緑・青のマスクを、DIB に書く並び（リトルエンディアンで赤・緑・青）にしたもの。
    fn color_bytes(self) -> [u8; TRAILING_MASKS_SIZE] {
        let mut bytes = [0; TRAILING_MASKS_SIZE];
        for (chunk, mask) in bytes
            .as_chunks_mut::<MASK_BYTES>()
            .0
            .iter_mut()
            .zip([self.red, self.green, self.blue])
        {
            *chunk = mask.to_le_bytes();
        }
        bytes
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn i32_at(bytes: &[u8], offset: usize) -> Option<i32> {
    Some(i32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

/// DIB のヘッダーを読み、ピクセルが最後まであるかを確認する。24 か 32 ビットの `BI_RGB` と、32 ビットの
/// `BI_BITFIELDS` だけを扱う。
///
/// `BI_BITFIELDS` では、マスクのあとにもう一度同じ赤・緑・青のマスクが続くことがある。Windows が `CF_BITMAP` や
/// `CF_DIB` から作った `CF_DIBV5` は、ヘッダーの中にマスクを持ちながら、ヘッダーのあとにも 12 バイトのマスクを
/// 置き、ピクセルはその後ろから始まる。その `CF_DIBV5` から作った `CF_DIB` は、ヘッダーのあとにマスクを 2 回
/// 並べ、ピクセルの末尾の 12 バイトが欠ける。どちらも、続く 12 バイトがマスクと同じならマスクとして読み飛ばす。
/// ヘッダーの中にマスクを持つ DIB は、読み飛ばしてもピクセルが最後まであるときだけ飛ばす（最初のピクセルが
/// マスクと同じ並びのこともある）。ヘッダーのあとにマスクを持つ DIB は常に飛ばし、欠けたものは長さで断る。
fn read_dib_layout(dib: &[u8]) -> Result<DibLayout, ImageError> {
    const SHORT_HEADER: ImageError = ImageError::Malformed("the header is short");
    let header_size = u32_at(dib, 0).ok_or(SHORT_HEADER)? as usize;
    if header_size < INFO_HEADER_SIZE || dib.len() < header_size {
        return Err(SHORT_HEADER);
    }
    let width = i32_at(dib, 4).ok_or(SHORT_HEADER)?;
    let height = i32_at(dib, 8).ok_or(SHORT_HEADER)?;
    let bit_count = u16_at(dib, 14).ok_or(SHORT_HEADER)?;
    let compression = u32_at(dib, 16).ok_or(SHORT_HEADER)?;
    let colors_used = u32_at(dib, 32).ok_or(SHORT_HEADER)?;
    if width <= 0 || height == 0 {
        return Err(ImageError::Malformed("the size is empty or negative"));
    }
    if bit_count != BITS_24 && bit_count != BITS_32 {
        return Err(ImageError::Unsupported(format!(
            "{bit_count} bits per pixel"
        )));
    }
    let (masks, trailing_masks) = if compression == BI_RGB.0 {
        (None, 0)
    } else if compression == BI_BITFIELDS.0 && bit_count == BITS_32 {
        let (masks_at, trailing_masks) = if header_size >= HEADER_SIZE_WITH_COLOR_MASKS {
            (INFO_HEADER_SIZE, 0)
        } else {
            (header_size, TRAILING_MASKS_SIZE)
        };
        let mask = |index: usize| {
            u32_at(dib, masks_at + index * 4).ok_or(ImageError::Malformed("the masks are short"))
        };
        let alpha = if header_size >= HEADER_SIZE_WITH_ALPHA_MASK {
            mask(3)?
        } else {
            0
        };
        let masks = Masks {
            red: mask(0)?,
            green: mask(1)?,
            blue: mask(2)?,
            alpha,
        };
        (Some(masks), trailing_masks)
    } else {
        return Err(ImageError::Unsupported(format!(
            "the compression {compression} with {bit_count} bits per pixel"
        )));
    };
    let width = width.unsigned_abs();
    let top_down = height < 0;
    let height = height.unsigned_abs();
    if exceeds_source_pixel_limit(width, height) {
        return Err(ImageError::TooLarge { width, height });
    }
    // 上限を超えないので、どれもあふれない。
    let stride = (width as usize * usize::from(bit_count / 8)).next_multiple_of(4);
    let pixel_bytes = stride * height as usize;
    let color_table = (colors_used as usize)
        .checked_mul(COLOR_TABLE_ENTRY_SIZE)
        .ok_or(ImageError::Malformed("the color table is too large"))?;

    let mut masks_end = header_size + trailing_masks;
    if let Some(masks) = masks
        && dib.get(masks_end..masks_end + TRAILING_MASKS_SIZE) == Some(&masks.color_bytes())
    {
        let in_header = trailing_masks == 0;
        let fits = masks_end
            .checked_add(TRAILING_MASKS_SIZE + pixel_bytes)
            .and_then(|end| end.checked_add(color_table))
            .is_some_and(|end| end <= dib.len());
        if !in_header || fits {
            masks_end += TRAILING_MASKS_SIZE;
        }
    }
    let pixel_offset = masks_end
        .checked_add(color_table)
        .ok_or(ImageError::Malformed("the color table is too large"))?;
    let has_all_pixels = pixel_offset
        .checked_add(pixel_bytes)
        .is_some_and(|end| end <= dib.len());
    if !has_all_pixels {
        return Err(ImageError::Malformed("the pixels are short"));
    }
    Ok(DibLayout {
        width,
        height,
        top_down,
        bit_count,
        masks,
        stride,
        pixel_offset,
    })
}

/// `value` の `mask` の部分を 8 ビットに広げた値。`mask` が 0 なら 0。
fn channel(value: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = u64::from(mask >> shift);
    let part = u64::from((value & mask) >> shift);
    // max は 0 でなく、part は max 以下なので、商は 255 以下。
    ((part * u64::from(u8::MAX) + max / 2) / max) as u8
}

/// DIB を RGBA にする。32 ビットでアルファを持つ形式でも、アルファがすべて 0 なら不透明にする（アルファを
/// 使わずに 0 を入れるアプリが多い）。
fn dib_to_rgba(dib: &[u8]) -> Result<Rgba, ImageError> {
    let layout = read_dib_layout(dib)?;
    let width = layout.width as usize;
    let height = layout.height as usize;
    let bytes_per_pixel = usize::from(layout.bit_count / 8);
    let stride = layout.stride;
    let source = &dib[layout.pixel_offset..][..stride * height];
    let has_alpha = match layout.masks {
        None => layout.bit_count == BITS_32,
        Some(masks) => masks.alpha != 0,
    };

    let mut pixels = Vec::with_capacity(width * height * RGBA_BYTES);
    for y in 0..height {
        let row = if layout.top_down { y } else { height - 1 - y };
        let row = &source[row * stride..][..width * bytes_per_pixel];
        for pixel in row.chunks_exact(bytes_per_pixel) {
            let rgba = match (layout.bit_count, layout.masks) {
                (BITS_24, _) => [pixel[2], pixel[1], pixel[0], OPAQUE],
                (_, None) => [pixel[2], pixel[1], pixel[0], pixel[3]],
                (_, Some(masks)) => {
                    let value = u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                    let alpha = if masks.alpha == 0 {
                        OPAQUE
                    } else {
                        channel(value, masks.alpha)
                    };
                    [
                        channel(value, masks.red),
                        channel(value, masks.green),
                        channel(value, masks.blue),
                        alpha,
                    ]
                }
            };
            pixels.extend_from_slice(&rgba);
        }
    }
    if has_alpha
        && pixels
            .as_chunks::<RGBA_BYTES>()
            .0
            .iter()
            .all(|[.., alpha]| *alpha == 0)
    {
        for [.., alpha] in pixels.as_chunks_mut::<RGBA_BYTES>().0 {
            *alpha = OPAQUE;
        }
    }
    Ok(Rgba {
        width: layout.width,
        height: layout.height,
        pixels,
    })
}

/// 保存先のフォルダ（一時フォルダの下の `fantermo\paste`）。
fn folder() -> PathBuf {
    FOLDER
        .iter()
        .fold(std::env::temp_dir(), |path, name| path.join(name))
}

/// 保存するファイルの名前。`stamp` は UNIX 時間のミリ秒、`process` はプロセスの ID、`attempt` は同じ名前が
/// あって作り直した回数。プロセスの ID を入れるので、同時に動いているほかの fantermo とはぶつからない。
fn file_name(stamp: u128, process: u32, attempt: u32) -> String {
    if attempt == 0 {
        format!("{FILE_PREFIX}-{stamp}-{process}.{FILE_EXTENSION}")
    } else {
        format!("{FILE_PREFIX}-{stamp}-{process}-{attempt}.{FILE_EXTENSION}")
    }
}

/// PNG のバイト列 `png` を保存先のフォルダに新しいファイルとして書き、そのパスを返す。フォルダがなければ作る。
pub fn save(png: &[u8]) -> io::Result<PathBuf> {
    save_in(&folder(), png)
}

/// 保存したファイルの名前の形（`pasted-image-` で始まり `.png` で終わる）か。片づけはこの形のファイルだけを
/// 消す。
fn is_pasted_image_name(name: &str) -> bool {
    name.strip_prefix(FILE_PREFIX)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(FILE_EXTENSION))
        .and_then(|rest| rest.strip_suffix('.'))
        .is_some_and(|middle| !middle.is_empty())
}

/// 保存先のフォルダ `folder` とその親（`fantermo`）が、再解析ポイント（シンボリックリンクやジャンクション）では
/// ないことを確認する。ほかのプロセスが一時フォルダに仕込んだリンクをたどって、別の場所に書いたり別の場所の
/// ファイルを消したりしないため。まだないフォルダは問わない。
fn ensure_no_reparse_point(folder: &Path) -> io::Result<()> {
    for path in [folder.parent(), Some(folder)].into_iter().flatten() {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::Error::other(format!(
                "{} is a symbolic link or a junction",
                path.display()
            )));
        }
    }
    Ok(())
}

/// PNG のバイト列 `png` をフォルダ `folder` に新しいファイルとして書き、そのパスを返す。すでにあるファイルは
/// 上書きせず、名前を変えて作る。フォルダかその親が再解析ポイントなら書かない。
fn save_in(folder: &Path, png: &[u8]) -> io::Result<PathBuf> {
    ensure_no_reparse_point(folder)?;
    std::fs::create_dir_all(folder)?;
    ensure_no_reparse_point(folder)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let process = std::process::id();
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let path = folder.join(file_name(stamp, process, attempt));
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = file.write_all(png) {
            drop(file);
            if let Err(removing) = std::fs::remove_file(&path) {
                tracing::warn!(
                    "failed to remove the partly written {}: {removing}",
                    path.display()
                );
            }
            return Err(e);
        }
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{MAX_NAME_ATTEMPTS} file names are taken in {}",
            folder.display()
        ),
    ))
}

/// 保存したファイル `path` を、接続方式が `backend` のタブに貼る文字列。ConPTY は Windows の形（`C:\...`）、
/// Cygwin は `/` で区切った Windows の形（`C:/...`）、WSL は既定のマウントのパス（`/mnt/c/...`）。空白や
/// シェルが特別に扱う文字を含むときだけ引用符で囲む。パスが UTF-8 で表せないときと、WSL でドライブ文字で
/// 始まらないときは `None`。
pub fn shell_text(path: &Path, backend: BackendKind) -> Option<String> {
    let text = path.to_str()?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    Some(match backend {
        BackendKind::Conpty => quote_for_windows(text),
        BackendKind::Cygwin => quote_for_posix(&text.replace('\\', "/")),
        BackendKind::Wsl => quote_for_posix(&wsl_path(path)?),
    })
}

/// 引用符で囲む必要がある（英数字と [`UNQUOTED_PUNCTUATION`] のほかの文字を含む）。
fn needs_quotes(text: &str) -> bool {
    !text
        .chars()
        .all(|c| c.is_alphanumeric() || UNQUOTED_PUNCTUATION.contains(c))
}

/// cmd と PowerShell に向けて、必要なら `"` で囲む。Windows のパスに `"` は入らない。
fn quote_for_windows(text: &str) -> String {
    if needs_quotes(text) {
        format!("\"{text}\"")
    } else {
        text.to_owned()
    }
}

/// POSIX のシェルに向けて、必要なら `'` で囲む。`'` そのものは `'\''` にする。
fn quote_for_posix(text: &str) -> String {
    if needs_quotes(text) {
        format!("'{}'", text.replace('\'', r"'\''"))
    } else {
        text.to_owned()
    }
}

/// 最後に更新したのが `modified` のファイルが、いま（`now`）消すほど古いか。更新した時刻がいまより先なら
/// 古くない。
fn is_old(modified: SystemTime, now: SystemTime) -> bool {
    now.duration_since(modified).is_ok_and(|age| age > MAX_AGE)
}

/// 別のスレッドで、保存先のフォルダの直下の古いファイルを消す。
pub fn remove_old_files_in_background() {
    let spawned = std::thread::Builder::new()
        .name("pasted-image-cleanup".into())
        .spawn(|| remove_old_files(&folder(), SystemTime::now()));
    if let Err(e) = spawned {
        tracing::warn!("failed to start a thread to remove old pasted images: {e}");
    }
}

/// フォルダ `folder` の直下の、保存したファイルの名前の形の通常のファイルのうち、いま（`now`）から見て古い
/// ものを消す。サブフォルダには入らない。フォルダかその親が再解析ポイントなら何もしない。消せなければ警告を
/// 残す。
fn remove_old_files(folder: &Path, now: SystemTime) {
    if let Err(e) = ensure_no_reparse_point(folder) {
        tracing::warn!("not removing old pasted images: {e}");
        return;
    }
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        // 一度も貼っていなければフォルダはない。
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!("cannot list the pasted images in {}: {e}", folder.display());
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!("cannot list the pasted images in {}: {e}", folder.display());
                return;
            }
        };
        let path = entry.path();
        let is_pasted_image = entry.file_name().to_str().is_some_and(is_pasted_image_name);
        // 種類はリンクをたどらずに見るので、シンボリックリンクは通常のファイルにならない。
        if !is_pasted_image || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
            Ok(modified) => modified,
            Err(e) => {
                tracing::warn!("cannot read the time of {}: {e}", path.display());
                continue;
            }
        };
        if !is_old(modified, now) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::debug!("removed an old pasted image {}", path.display()),
            // 同時に起動したほかの fantermo が先に消した。
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("failed to remove {}: {e}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 幅 `width`、高さ `height`（負なら上から並ぶ）、`bit_count` ビット、圧縮 `compression` の DIB。
    /// ヘッダーは `header_size` バイトで、`masks`（赤・緑・青・アルファ）があればヘッダーの 40 バイト目から
    /// 書く。`trailing` はヘッダーのあとに続けるもの、`pixels` は行の詰め物を含むピクセル。
    fn dib(
        header_size: usize,
        size: (i32, i32),
        bit_count: u16,
        compression: u32,
        masks: Option<[u32; 4]>,
        trailing: &[u8],
        pixels: &[u8],
    ) -> Vec<u8> {
        let mut bytes = vec![0; header_size];
        bytes[0..4].copy_from_slice(&(header_size as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&size.0.to_le_bytes());
        bytes[8..12].copy_from_slice(&size.1.to_le_bytes());
        bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
        bytes[14..16].copy_from_slice(&bit_count.to_le_bytes());
        bytes[16..20].copy_from_slice(&compression.to_le_bytes());
        if let Some(masks) = masks {
            for (index, mask) in masks.iter().enumerate() {
                let at = INFO_HEADER_SIZE + index * 4;
                if at + 4 <= header_size {
                    bytes[at..at + 4].copy_from_slice(&mask.to_le_bytes());
                }
            }
        }
        bytes.extend_from_slice(trailing);
        bytes.extend_from_slice(pixels);
        bytes
    }

    /// `BITMAPV5HEADER` のバイト数。
    const V5_HEADER_SIZE: usize = 124;

    /// 赤・緑・青・アルファの標準のマスク（BGRA の並び）。
    const BGRA_MASKS: [u32; 4] = [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000];

    #[test]
    fn a_bottom_up_24_bit_dib_becomes_rows_from_the_top() {
        // 2×2。行は 6 バイトを 8 バイトに詰める。下の行から並ぶ。
        let pixels = [
            // 下の行: 青、白
            255, 0, 0, 255, 255, 255, 0, 0, //
            // 上の行: 赤、緑
            0, 0, 255, 0, 255, 0, 0, 0,
        ];
        let rgba = dib_to_rgba(&dib(40, (2, 2), 24, BI_RGB.0, None, &[], &pixels)).unwrap();
        assert_eq!(
            rgba,
            Rgba {
                width: 2,
                height: 2,
                pixels: vec![
                    255, 0, 0, 255, 0, 255, 0, 255, //
                    0, 0, 255, 255, 255, 255, 255, 255,
                ],
            }
        );
    }

    #[test]
    fn a_top_down_32_bit_dib_keeps_its_alpha() {
        let pixels = [
            // 上の行: 半透明の赤、不透明の緑
            0, 0, 255, 128, 0, 255, 0, 255, //
            // 下の行: 透明の青、不透明の白
            255, 0, 0, 0, 255, 255, 255, 255,
        ];
        let rgba = dib_to_rgba(&dib(40, (2, -2), 32, BI_RGB.0, None, &[], &pixels)).unwrap();
        assert_eq!(
            rgba.pixels,
            [
                255, 0, 0, 128, 0, 255, 0, 255, //
                0, 0, 255, 0, 255, 255, 255, 255,
            ]
        );
    }

    #[test]
    fn a_32_bit_dib_whose_alpha_is_all_zero_is_opaque() {
        let pixels = [0, 0, 255, 0, 255, 0, 0, 0];
        let rgba = dib_to_rgba(&dib(40, (2, 1), 32, BI_RGB.0, None, &[], &pixels)).unwrap();
        assert_eq!(rgba.pixels, [255, 0, 0, 255, 0, 0, 255, 255]);

        let v5 = dib(
            V5_HEADER_SIZE,
            (2, 1),
            32,
            BI_BITFIELDS.0,
            Some(BGRA_MASKS),
            &[],
            &pixels,
        );
        assert_eq!(
            dib_to_rgba(&v5).unwrap().pixels,
            [255, 0, 0, 255, 0, 0, 255, 255]
        );
    }

    #[test]
    fn bitfields_follow_the_masks_in_the_header_or_after_it() {
        // 赤・緑・青の順に下位から並ぶ形（RGBX）。
        let rgbx = [0x0000_00ff, 0x0000_ff00, 0x00ff_0000];
        let pixels = [10, 20, 30, 0];
        let after = dib(
            40,
            (1, 1),
            32,
            BI_BITFIELDS.0,
            None,
            &rgbx
                .iter()
                .flat_map(|mask: &u32| mask.to_le_bytes())
                .collect::<Vec<_>>(),
            &pixels,
        );
        // アルファのマスクがないので不透明。
        assert_eq!(dib_to_rgba(&after).unwrap().pixels, [10, 20, 30, 255]);

        let v5 = dib(
            V5_HEADER_SIZE,
            (1, 1),
            32,
            BI_BITFIELDS.0,
            Some(BGRA_MASKS),
            &[],
            &[10, 20, 30, 40],
        );
        assert_eq!(dib_to_rgba(&v5).unwrap().pixels, [30, 20, 10, 40]);
    }

    /// 赤・緑・青のマスク（BGRX の並び）を DIB に書く形にしたもの。
    fn bgrx_mask_bytes() -> Vec<u8> {
        BGRA_MASKS[..3]
            .iter()
            .flat_map(|mask| mask.to_le_bytes())
            .collect()
    }

    /// 4×2 の 32 ビットのピクセル（下の行が 0x11 から 0x20、上の行が 0x01 から 0x10）。
    fn four_by_two_pixels() -> Vec<u8> {
        (0x11u8..=0x20).chain(0x01..=0x10).collect()
    }

    /// [`four_by_two_pixels`] をアルファなしで読んだ RGBA。
    const FOUR_BY_TWO_RGBA: [u8; 32] = [
        0x03, 0x02, 0x01, 0xff, 0x07, 0x06, 0x05, 0xff, 0x0b, 0x0a, 0x09, 0xff, 0x0f, 0x0e, 0x0d,
        0xff, //
        0x13, 0x12, 0x11, 0xff, 0x17, 0x16, 0x15, 0xff, 0x1b, 0x1a, 0x19, 0xff, 0x1f, 0x1e, 0x1d,
        0xff,
    ];

    #[test]
    fn a_v5_dib_made_by_windows_has_the_masks_again_after_the_header() {
        // CF_BITMAP だけを置いたときに Windows が作る CF_DIBV5 の形（Windows 11 で読んだもの）。ヘッダーの
        // 中のマスクのアルファは 0 で、ヘッダーのあとに赤・緑・青のマスクが続く。
        let [red, green, blue, _] = BGRA_MASKS;
        let v5 = dib(
            V5_HEADER_SIZE,
            (4, 2),
            32,
            BI_BITFIELDS.0,
            Some([red, green, blue, 0]),
            &bgrx_mask_bytes(),
            &four_by_two_pixels(),
        );
        assert_eq!(v5.len(), 168);
        assert_eq!(dib_to_rgba(&v5).unwrap().pixels, FOUR_BY_TWO_RGBA);
    }

    #[test]
    fn a_v5_dib_whose_first_pixels_look_like_the_masks_is_read_as_is() {
        // マスクを後ろに持たない本物の CF_DIBV5 で、下の行の頭の 3 ピクセルがマスクと同じ並び（赤・緑・青）。
        let mut pixels = bgrx_mask_bytes();
        pixels.extend_from_slice(&[1, 2, 3, 0]);
        let [red, green, blue, _] = BGRA_MASKS;
        let v5 = dib(
            V5_HEADER_SIZE,
            (4, 1),
            32,
            BI_BITFIELDS.0,
            Some([red, green, blue, 0]),
            &[],
            &pixels,
        );
        assert_eq!(
            dib_to_rgba(&v5).unwrap().pixels,
            [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 3, 2, 1, 255]
        );
    }

    #[test]
    fn a_dib_made_by_windows_from_its_v5_is_refused_for_its_short_pixels() {
        // Windows が作った CF_DIBV5 のあとに CF_DIB を読むと、マスクが 2 回並び、ピクセルの末尾の
        // 12 バイトが欠ける（Windows 11 で読んだもの）。
        let mut trailing = bgrx_mask_bytes();
        trailing.extend(bgrx_mask_bytes());
        let pixels = four_by_two_pixels();
        let broken = dib(
            40,
            (4, 2),
            32,
            BI_BITFIELDS.0,
            None,
            &trailing,
            &pixels[..pixels.len() - TRAILING_MASKS_SIZE],
        );
        assert_eq!(broken.len(), 84);
        assert!(matches!(
            dib_to_rgba(&broken),
            Err(ImageError::Malformed("the pixels are short"))
        ));
        assert!(check(&Image::Dib(broken)).is_err());

        // 作られる前の、マスクが 1 回の CF_DIB は読める。
        let whole = dib(
            40,
            (4, 2),
            32,
            BI_BITFIELDS.0,
            None,
            &bgrx_mask_bytes(),
            &pixels,
        );
        assert_eq!(dib_to_rgba(&whole).unwrap().pixels, FOUR_BY_TWO_RGBA);
        assert!(check(&Image::Dib(whole)).is_ok());
    }

    #[test]
    fn a_color_table_before_the_pixels_is_skipped() {
        let mut bytes = dib(40, (1, 1), 24, BI_RGB.0, None, &[9; 8], &[1, 2, 3, 0]);
        bytes[32..36].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(dib_to_rgba(&bytes).unwrap().pixels, [3, 2, 1, 255]);
    }

    #[test]
    fn unsupported_or_broken_dibs_are_refused() {
        let palette = dib(40, (1, 1), 8, BI_RGB.0, None, &[0; 1024], &[0; 4]);
        assert!(matches!(
            dib_to_rgba(&palette),
            Err(ImageError::Unsupported(_))
        ));
        let sixteen = dib(40, (1, 1), 16, BI_RGB.0, None, &[], &[0; 4]);
        assert!(matches!(
            dib_to_rgba(&sixteen),
            Err(ImageError::Unsupported(_))
        ));
        let run_length = dib(40, (1, 1), 24, 1, None, &[], &[0; 4]);
        assert!(matches!(
            dib_to_rgba(&run_length),
            Err(ImageError::Unsupported(_))
        ));
        let short = dib(40, (2, 2), 24, BI_RGB.0, None, &[], &[0; 15]);
        assert!(matches!(dib_to_rgba(&short), Err(ImageError::Malformed(_))));
        assert!(matches!(
            dib_to_rgba(&[0; 20]),
            Err(ImageError::Malformed(_))
        ));
        let empty = dib(40, (0, 1), 24, BI_RGB.0, None, &[], &[]);
        assert!(matches!(dib_to_rgba(&empty), Err(ImageError::Malformed(_))));
    }

    #[test]
    fn a_dib_over_the_pixel_limit_is_refused_before_reading_the_pixels() {
        let huge = dib(40, (20_000, 5_001), 32, BI_RGB.0, None, &[], &[]);
        assert!(matches!(
            dib_to_rgba(&huge),
            Err(ImageError::TooLarge {
                width: 20_000,
                height: 5_001
            })
        ));
        // 上限ちょうどなら大きさでは断らない（ピクセルが足りないので壊れている）。
        let limit = dib(40, (20_000, -5_000), 32, BI_RGB.0, None, &[], &[]);
        assert!(matches!(dib_to_rgba(&limit), Err(ImageError::Malformed(_))));
    }

    #[test]
    fn a_dib_becomes_a_png_that_reads_back_the_same() {
        let pixels = [0, 0, 255, 0, 255, 0, 0, 0];
        let png = to_png(Image::Dib(dib(
            40,
            (2, 1),
            32,
            BI_RGB.0,
            None,
            &[],
            &pixels,
        )))
        .unwrap();
        let mut reader = png::Decoder::new(Cursor::new(&png)).read_info().unwrap();
        let mut read = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut read).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(
            &read[..info.buffer_size()],
            [255, 0, 0, 255, 0, 0, 255, 255]
        );

        // PNG はそのまま使い、PNG でなければ断る。
        assert_eq!(to_png(Image::Png(png.clone())).unwrap(), png);
        assert!(matches!(
            to_png(Image::Png(b"not a png".to_vec())),
            Err(ImageError::Decode(_))
        ));
    }

    #[test]
    fn channels_are_widened_to_eight_bits() {
        assert_eq!(channel(0x0000_7c00, 0x0000_7c00), 255);
        assert_eq!(channel(0x0000_0000, 0x0000_7c00), 0);
        assert_eq!(channel(0x0000_4000, 0x0000_7c00), 132);
        assert_eq!(channel(0x1234_5678, 0), 0);
    }

    #[test]
    fn the_pasted_path_follows_the_backend() {
        let plain = Path::new(r"C:\Users\a\AppData\Local\Temp\fantermo\paste\pasted-image-1-2.png");
        assert_eq!(
            shell_text(plain, BackendKind::Conpty).unwrap(),
            r"C:\Users\a\AppData\Local\Temp\fantermo\paste\pasted-image-1-2.png"
        );
        assert_eq!(
            shell_text(plain, BackendKind::Cygwin).unwrap(),
            "C:/Users/a/AppData/Local/Temp/fantermo/paste/pasted-image-1-2.png"
        );
        assert_eq!(
            shell_text(plain, BackendKind::Wsl).unwrap(),
            "/mnt/c/Users/a/AppData/Local/Temp/fantermo/paste/pasted-image-1-2.png"
        );
        let verbatim = Path::new(r"\\?\C:\Temp\p.png");
        assert_eq!(
            shell_text(verbatim, BackendKind::Conpty).unwrap(),
            r"C:\Temp\p.png"
        );
        assert_eq!(
            shell_text(verbatim, BackendKind::Cygwin).unwrap(),
            "C:/Temp/p.png"
        );
        // 英数字でない文字でも、ほかの言語の文字は囲まない。
        let japanese = Path::new(r"C:\Users\山田\p.png");
        assert_eq!(
            shell_text(japanese, BackendKind::Wsl).unwrap(),
            "/mnt/c/Users/山田/p.png"
        );
        assert_eq!(
            shell_text(Path::new(r"\\server\share\p.png"), BackendKind::Wsl),
            None
        );
    }

    #[test]
    fn the_pasted_path_is_quoted_only_when_it_has_special_characters() {
        let spaced = Path::new(r"C:\Users\a b\p.png");
        assert_eq!(
            shell_text(spaced, BackendKind::Conpty).unwrap(),
            r#""C:\Users\a b\p.png""#
        );
        assert_eq!(
            shell_text(spaced, BackendKind::Cygwin).unwrap(),
            "'C:/Users/a b/p.png'"
        );
        assert_eq!(
            shell_text(spaced, BackendKind::Wsl).unwrap(),
            "'/mnt/c/Users/a b/p.png'"
        );
        let apostrophe = Path::new(r"C:\Users\o'neil\p.png");
        assert_eq!(
            shell_text(apostrophe, BackendKind::Conpty).unwrap(),
            r#""C:\Users\o'neil\p.png""#
        );
        assert_eq!(
            shell_text(apostrophe, BackendKind::Cygwin).unwrap(),
            r"'C:/Users/o'\''neil/p.png'"
        );
        assert_eq!(
            shell_text(apostrophe, BackendKind::Wsl).unwrap(),
            r"'/mnt/c/Users/o'\''neil/p.png'"
        );
        for special in ["a&b", "a(b)", "a$b", "a;b", "a~b", "a%b"] {
            let path = PathBuf::from(format!(r"C:\{special}\p.png"));
            assert!(
                shell_text(&path, BackendKind::Conpty)
                    .unwrap()
                    .starts_with('"'),
                "{special}"
            );
            assert!(
                shell_text(&path, BackendKind::Cygwin)
                    .unwrap()
                    .starts_with('\''),
                "{special}"
            );
        }
    }

    #[test]
    fn files_older_than_a_day_are_old() {
        let now = UNIX_EPOCH + Duration::from_secs(10 * 24 * 60 * 60);
        assert!(is_old(now - MAX_AGE - Duration::from_secs(1), now));
        assert!(!is_old(now - MAX_AGE, now));
        assert!(!is_old(now - Duration::from_secs(60), now));
        // 時計が戻ったなどで先の時刻のファイルは消さない。
        assert!(!is_old(now + Duration::from_secs(60), now));
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fantermo-pasted-image-test-{}-{name}",
            std::process::id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        dir
    }

    #[test]
    fn saving_twice_makes_two_files_without_overwriting() {
        let dir = scratch_dir("save");
        let first = save_in(&dir, b"first").unwrap();
        let second = save_in(&dir, b"second").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        for path in [&first, &second] {
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("pasted-image-"), "{name}");
            assert!(name.ends_with(".png"), "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_names_carry_the_process_and_the_attempt() {
        assert_eq!(file_name(5, 7, 0), "pasted-image-5-7.png");
        assert_eq!(file_name(5, 7, 2), "pasted-image-5-7-2.png");
    }

    #[test]
    fn only_saved_file_names_are_pasted_images() {
        assert!(is_pasted_image_name("pasted-image-5-7.png"));
        assert!(is_pasted_image_name("pasted-image-5-7-2.png"));
        assert!(is_pasted_image_name(&file_name(1, 2, 3)));
        assert!(!is_pasted_image_name("pasted-image-.png"));
        assert!(!is_pasted_image_name("pasted-image.png"));
        assert!(!is_pasted_image_name("pasted-image-5-7.png.txt"));
        assert!(!is_pasted_image_name("pasted-image-5-7.jpg"));
        assert!(!is_pasted_image_name("old.png"));
        assert!(!is_pasted_image_name("notes.txt"));
    }

    /// 古い時刻にした、中身が `x` のファイルを作る。
    fn write_old_file(path: &Path, now: SystemTime) {
        std::fs::write(path, b"x").unwrap();
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(now - MAX_AGE - Duration::from_secs(60))
            .unwrap();
    }

    #[test]
    fn only_old_pasted_images_directly_in_the_folder_are_removed() {
        let dir = scratch_dir("remove");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let now = SystemTime::now();
        let old = dir.join("pasted-image-1-2.png");
        let fresh = dir.join("pasted-image-3-4.png");
        let old_other = dir.join("notes.txt");
        let old_in_sub = sub.join("pasted-image-1-2.png");
        for path in [&old, &old_other, &old_in_sub] {
            write_old_file(path, now);
        }
        std::fs::write(&fresh, b"x").unwrap();
        remove_old_files(&dir, now);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(old_other.exists());
        assert!(old_in_sub.exists());
        std::fs::remove_dir_all(&dir).unwrap();
        // フォルダがなければ何もしない。
        remove_old_files(&dir, now);
    }

    /// `target` を指すジャンクション `link` を作る（管理者の権限は要らない）。
    fn make_junction(link: &Path, target: &Path) {
        use std::os::windows::process::CommandExt;

        use windows::Win32::System::Threading::CREATE_NO_WINDOW;

        let output = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink /J: {output:?}");
    }

    #[test]
    fn junctions_to_the_folder_or_its_parent_are_not_followed() {
        let dir = scratch_dir("junction");
        let now = SystemTime::now();
        // 保存先のフォルダそのものがジャンクション。
        let victim = dir.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        let old = victim.join("pasted-image-1-2.png");
        write_old_file(&old, now);
        let parent = dir.join("fantermo");
        std::fs::create_dir_all(&parent).unwrap();
        let paste = parent.join("paste");
        make_junction(&paste, &victim);
        remove_old_files(&paste, now);
        assert!(old.exists());
        assert!(save_in(&paste, b"x").is_err());
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 1);
        std::fs::remove_dir(&paste).unwrap();

        // 親（`fantermo`）がジャンクション。
        let elsewhere = dir.join("elsewhere");
        let old_elsewhere = elsewhere.join("paste").join("pasted-image-1-2.png");
        std::fs::create_dir_all(old_elsewhere.parent().unwrap()).unwrap();
        write_old_file(&old_elsewhere, now);
        let linked_parent = dir.join("linked");
        make_junction(&linked_parent, &elsewhere);
        remove_old_files(&linked_parent.join("paste"), now);
        assert!(old_elsewhere.exists());
        assert!(save_in(&linked_parent.join("paste"), b"x").is_err());
        std::fs::remove_dir(&linked_parent).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
