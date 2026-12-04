use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::slice;

use pdalink_core::{ConnectionProfile, Transport, parse_connection_uri};
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OPENFILENAMEW,
};
use windows::core::{PCWSTR, PWSTR};
use zeroize::{Zeroize, Zeroizing};

const MAX_URI_BYTES: u64 = 4096;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 4096;

pub fn from_stdin() -> io::Result<ConnectionProfile> {
    let mut input = Zeroizing::new(Vec::new());
    io::stdin()
        .take(MAX_URI_BYTES + 1)
        .read_to_end(&mut input)?;
    from_bytes(&input)
}

pub fn from_clipboard() -> io::Result<ConnectionProfile> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|_| io::Error::other("The clipboard could not be opened"))?;
    if let Ok(text) = clipboard.get_text() {
        let text = Zeroizing::new(text);
        if let Ok(profile) = from_bytes(text.as_bytes()) {
            return Ok(profile);
        }
    }
    if let Ok(image) = clipboard.get_image() {
        let pixels = Zeroizing::new(image.bytes.into_owned());
        let width = image.width.min(u32::MAX as usize) as u32;
        let height = image.height.min(u32::MAX as usize) as u32;
        if width <= MAX_IMAGE_DIMENSION
            && height <= MAX_IMAGE_DIMENSION
            && let Some(pixels) = image::ImageBuffer::from_raw(width, height, pixels.as_slice())
        {
            let mono =
                image::imageops::grayscale(&pixels as &image::ImageBuffer<image::Rgba<u8>, _>);
            return from_image(mono);
        }
    }
    Err(io::Error::other(
        "Copy a PdaLink connection URI or QR image to the clipboard",
    ))
}

pub fn from_qr_file(path: &Path) -> io::Result<ConnectionProfile> {
    let file = File::open(path)?;
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other("QR image file is larger than 16 MiB"));
    }
    let mut reader =
        image::ImageReader::new(io::Cursor::new(bytes.as_slice())).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| io::Error::other("Cannot decode the QR image"))?;
    from_image(image.into_luma8())
}

fn from_image(mut image: image::GrayImage) -> io::Result<ConnectionProfile> {
    let (width, height) = image.dimensions();
    let mut prepared =
        rqrr::PreparedImage::prepare_from_greyscale(width as usize, height as usize, |x, y| {
            image.get_pixel(x as u32, y as u32).0[0]
        });
    image.as_mut().zeroize();
    let mut found = None;
    for grid in prepared.detect_grids() {
        let mut bytes = Zeroizing::new(Vec::new());
        if grid.decode_to(&mut *bytes).is_ok()
            && let Ok(profile) = from_bytes(&bytes)
        {
            if found.is_some() {
                return Err(io::Error::other(
                    "QR image has multiple PdaLink registrations",
                ));
            }
            found = Some(profile);
        }
    }
    found.ok_or_else(|| io::Error::other("QR image has no valid PdaLink registration"))
}

pub fn choose_qr_file(owner: HWND) -> io::Result<Option<PathBuf>> {
    let mut buffer = [0_u16; 4096];
    let filter: Vec<_> = "QR images (*.png;*.jpg;*.jpeg)\0*.png;*.jpg;*.jpeg\0\0"
        .encode_utf16()
        .collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() {
        use std::os::windows::ffi::OsStringExt;
        let end = buffer
            .iter()
            .position(|character| *character == 0)
            .unwrap_or(0);
        Ok(Some(std::ffi::OsString::from_wide(&buffer[..end]).into()))
    } else {
        let code = unsafe { CommDlgExtendedError() };
        if code.0 == 0 {
            Ok(None)
        } else {
            Err(io::Error::other(format!(
                "Cannot open the QR file picker ({})",
                code.0
            )))
        }
    }
}

pub fn save(path: &Path, profile: &ConnectionProfile) -> io::Result<()> {
    let uri = profile.canonical_uri();
    let mut plaintext = Zeroizing::new(uri.expose().as_bytes().to_vec());
    let output = protect(&mut plaintext, true)?;
    crate::runtime::replace(path, output.bytes())
}

pub fn load(path: &Path) -> io::Result<Option<ConnectionProfile>> {
    let mut input = match fs::read(path) {
        Ok(input) => input,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if input.len() > 32 * 1024 {
        return Err(io::Error::other("Saved registration is too large"));
    }
    let plaintext = protect(&mut input, false)?;
    from_bytes(plaintext.bytes()).map(Some)
}

fn from_bytes(input: &[u8]) -> io::Result<ConnectionProfile> {
    if input.len() as u64 > MAX_URI_BYTES {
        return Err(io::Error::other("Connection URI is too long"));
    }
    let uri =
        std::str::from_utf8(input).map_err(|_| io::Error::other("Connection URI is not UTF-8"))?;
    let profile = parse_connection_uri(uri).map_err(io::Error::other)?;
    if profile.transport != Transport::WifiDirect || !profile.ssid.starts_with("DIRECT-") {
        return Err(io::Error::other("Register a PdaLink Wi-Fi Direct group"));
    }
    Ok(profile)
}

fn protect(data: &mut [u8], encrypt: bool) -> io::Result<DpapiBlob> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into().map_err(io::Error::other)?,
        pbData: data.as_mut_ptr(),
    };
    let mut output = DpapiBlob(CRYPT_INTEGER_BLOB::default());
    // DPAPI binds ciphertext to the current Windows user. Windows owns the returned
    // allocation and the blob guard erases it and frees it using LocalFree.
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                windows::core::w!("PdaLink registration"),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        }
    }
    .map_err(io::Error::other)?;
    Ok(output)
}

struct DpapiBlob(CRYPT_INTEGER_BLOB);

impl DpapiBlob {
    fn bytes(&self) -> &[u8] {
        if self.0.pbData.is_null() {
            return &[];
        }
        unsafe { slice::from_raw_parts(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for DpapiBlob {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            unsafe {
                slice::from_raw_parts_mut(self.0.pbData, self.0.cbData as usize).zeroize();
                let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
            }
        }
    }
}
