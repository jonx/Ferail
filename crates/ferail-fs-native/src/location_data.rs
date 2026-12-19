//! Remove where a photo was taken from a JPEG or TIFF file.
//!
//! A photo can say where it was taken in three places, and all three are
//! handled:
//!
//! - **EXIF**: the GPS directory (latitude, longitude, altitude, time).
//! - **XMP**: the `exif:GPS…` properties, and the place names in
//!   `photoshop:City` / `State` / `Country`, `Iptc4xmpCore:Location` /
//!   `CountryCode` and `Iptc4xmpExt:LocationCreated` / `LocationShown`.
//! - **IPTC**: the city, sublocation, province, country and content
//!   location datasets.
//!
//! Every edit is a patch of the same length as what it replaces: a
//! directory entry is dropped by closing the gap inside its own table, a GPS
//! value is zeroed, an XMP property is overwritten with spaces, an IPTC
//! block is compacted and padded with zeros. The file keeps its size and
//! every offset in it stays valid, so the pixels, the thumbnail, the colour
//! profile and any image appended after the first (a gain map, a depth map)
//! are not rewritten and cannot be damaged. Nothing is recompressed.
//!
//! The write follows the editors' pattern: a backup copy beside the file
//! first, then the patches into the file itself (same inode, so tags,
//! permissions and the creation date survive), then a second read that must
//! find no location left before the backup is removed.
//!
//! Out of reach, and reported instead of half done: BigTIFF, XMP that is
//! not UTF-8, location properties inside an *extended* XMP packet (its
//! checksum forbids editing in place), and whatever a camera hides in its
//! private maker notes. See docs/features/LOCATION_DATA.md.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Which kinds of location data a file holds (or held, after a removal).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocationFound {
    /// An EXIF GPS directory.
    pub exif_gps: bool,
    /// GPS or place-name properties in XMP.
    pub xmp: bool,
    /// Place-name datasets in IPTC.
    pub iptc: bool,
}

impl LocationFound {
    pub fn any(self) -> bool {
        self.exif_gps || self.xmp || self.iptc
    }
}

/// Why a file's location data could not be read or removed.
#[derive(Debug)]
pub enum LocationError {
    /// Not a file this module edits, with the reason.
    NotSupported(&'static str),
    /// The file's metadata does not parse; it was left untouched.
    Malformed(&'static str),
    Io(io::Error),
    /// The second read still found location data. The file was restored
    /// from its backup.
    NotRemoved,
}

impl std::fmt::Display for LocationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSupported(why) => write!(f, "not supported: {why}"),
            Self::Malformed(why) => write!(f, "damaged metadata: {why}"),
            Self::Io(error) => write!(f, "{error}"),
            Self::NotRemoved => f.write_str("location data was still present after the edit"),
        }
    }
}

impl From<io::Error> for LocationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, LocationError>;

/// Whether a file of this name is one [`remove_location_data`] handles:
/// decided by extension alone, so a menu can ask without touching the disk.
pub fn is_location_candidate(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ["jpg", "jpeg", "jpe", "tif", "tiff"]
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// What location data `path` holds. Reads the metadata blocks only.
pub fn location_data_in(path: &Path) -> Result<LocationFound> {
    ferail_core::path_guard::assert_off_ui_thread("location_data::location_data_in");
    let mut file = File::open(path)?;
    Ok(plan(&mut file)?.found)
}

/// Remove every kind of location data from the JPEG or TIFF at `path` and
/// report what was removed. A file with none is not written at all.
pub fn remove_location_data(path: &Path) -> Result<LocationFound> {
    ferail_core::path_guard::assert_off_ui_thread("location_data::remove_location_data");
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(LocationError::NotSupported("not a regular file"));
    }
    let planned = {
        let mut file = File::open(path)?;
        plan(&mut file)?
    };
    if !planned.found.any() {
        return Ok(planned.found);
    }

    // The original, whole, beside the file before a byte of it changes.
    let backup = backup_sibling(path);
    fs::copy(path, &backup)?;
    let patched = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new().write(true).open(path)?;
        for patch in &planned.patches {
            file.seek(SeekFrom::Start(patch.offset))?;
            file.write_all(&patch.bytes)?;
        }
        file.sync_all()?;
        Ok(())
    })();
    // Prove it: the same reader must now find nothing.
    let verified = patched.and_then(|()| {
        let mut file = File::open(path)?;
        if plan(&mut file)?.found.any() {
            Err(LocationError::NotRemoved)
        } else {
            Ok(())
        }
    });
    match verified {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(planned.found)
        }
        Err(error) => {
            // Put the original bytes back into the same file. If even that
            // fails the backup stays beside it.
            if fs::copy(&backup, path).is_ok() {
                let _ = fs::remove_file(&backup);
            }
            Err(error)
        }
    }
}

/// A hidden, unique name beside `path` for the backup copy.
fn backup_sibling(path: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(
        ".{name}.ferail-location-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

// ---------------------------------------------------------------------------
// Running over files and folders
// ---------------------------------------------------------------------------

/// Live counters of a [`remove_location_data_under`] run, sampled by the UI.
#[derive(Default)]
pub struct LocationProgress {
    /// JPEG and TIFF files examined so far.
    pub examined: AtomicU64,
    /// Files location data was removed from.
    pub cleaned: AtomicU64,
    /// Files that had none.
    pub clean_already: AtomicU64,
    /// Files skipped because their content is not on this computer (a cloud
    /// placeholder): reading them would download them.
    pub not_downloaded: AtomicU64,
    /// Files that could not be handled.
    pub failed: AtomicU64,
}

/// Remove location data from every JPEG and TIFF among `targets`: a file is
/// handled itself, a folder with everything underneath. Symlinks are not
/// followed. `on_failure` hears each file that could not be handled; the
/// run goes on. Stops at the next file once `cancel` is set.
pub fn remove_location_data_under(
    targets: &[PathBuf],
    cancel: &AtomicBool,
    progress: &LocationProgress,
    mut on_failure: impl FnMut(PathBuf, LocationError),
) {
    ferail_core::path_guard::assert_off_ui_thread("location_data::remove_location_data_under");
    let bump = |counter: &AtomicU64| {
        counter.fetch_add(1, Ordering::Relaxed);
    };
    let handle = |path: PathBuf, on_failure: &mut dyn FnMut(PathBuf, LocationError)| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !is_location_candidate(&name) {
            return;
        }
        if fs::symlink_metadata(&path).is_ok_and(|meta| crate::dupes::is_dataless(&meta)) {
            bump(&progress.not_downloaded);
            return;
        }
        bump(&progress.examined);
        match remove_location_data(&path) {
            Ok(found) if found.any() => bump(&progress.cleaned),
            Ok(_) => bump(&progress.clean_already),
            Err(error) => {
                bump(&progress.failed);
                on_failure(path, error);
            }
        }
    };
    let mut folders: Vec<PathBuf> = Vec::new();
    for target in targets {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        match fs::symlink_metadata(target) {
            Ok(meta) if meta.is_dir() => folders.push(target.clone()),
            Ok(meta) if meta.file_type().is_file() => handle(target.clone(), &mut on_failure),
            _ => {}
        }
    }
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                handle(entry.path(), &mut on_failure);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Planning: what to change, as same-length patches
// ---------------------------------------------------------------------------

struct Patch {
    offset: u64,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Plan {
    found: LocationFound,
    patches: Vec<Patch>,
}

const MAX_SEGMENTS: usize = 4096;
const MAX_IFDS: usize = 64;
const MAX_IFD_ENTRIES: usize = 8192;
/// A metadata block larger than this is not something a camera writes.
const MAX_BLOCK: u64 = 64 * 1024 * 1024;

fn plan<R: Read + Seek>(file: &mut R) -> Result<Plan> {
    let len = file.seek(SeekFrom::End(0))?;
    let mut magic = [0u8; 4];
    file.seek(SeekFrom::Start(0))?;
    if file.read(&mut magic)? < 4 {
        return Err(LocationError::NotSupported("not a JPEG or TIFF image"));
    }
    let mut plan = Plan::default();
    match magic {
        [0xFF, 0xD8, ..] => plan_jpeg(file, 0, len, &mut plan, true)?,
        [b'I', b'I', 42, 0] | [b'M', b'M', 0, 42] => plan_tiff(file, 0, len, &mut plan)?,
        [b'I', b'I', 43, 0] | [b'M', b'M', 0, 43] => {
            return Err(LocationError::NotSupported("BigTIFF"));
        }
        _ => return Err(LocationError::NotSupported("not a JPEG or TIFF image")),
    }
    Ok(plan)
}

fn read_at<R: Read + Seek>(file: &mut R, offset: u64, len: u64) -> Result<Vec<u8>> {
    if len > MAX_BLOCK {
        return Err(LocationError::Malformed("metadata block too large"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0u8; len as usize];
    file.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            LocationError::Malformed("metadata runs past the end of the file")
        } else {
            LocationError::Io(error)
        }
    })?;
    Ok(bytes)
}

// ---- JPEG -----------------------------------------------------------------

const EXIF_HEADER: &[u8] = b"Exif\0\0";
const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const XMP_EXTENSION_HEADER: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const PHOTOSHOP_HEADER: &[u8] = b"Photoshop 3.0\0";
const MPF_HEADER: &[u8] = b"MPF\0";

/// Walk the segments of the JPEG starting at `start` up to its image data.
/// `follow_mpf` also plans the further images a Multi-Picture index points
/// at (each is a whole JPEG with metadata of its own).
fn plan_jpeg<R: Read + Seek>(
    file: &mut R,
    start: u64,
    file_len: u64,
    plan: &mut Plan,
    follow_mpf: bool,
) -> Result<()> {
    let mut pos = start + 2;
    let mut more_images: Vec<u64> = Vec::new();
    for _ in 0..MAX_SEGMENTS {
        if pos + 4 > file_len {
            return Ok(());
        }
        let head = read_at(file, pos, 4)?;
        if head[0] != 0xFF {
            return Err(LocationError::Malformed("JPEG segment marker expected"));
        }
        let marker = head[1];
        match marker {
            // Fill byte before a marker.
            0xFF => {
                pos += 1;
                continue;
            }
            // Start of scan or end of image: the metadata is behind us.
            0xDA | 0xD9 => break,
            // Markers without a length.
            0x01 | 0xD0..=0xD7 | 0xD8 => {
                pos += 2;
                continue;
            }
            _ => {}
        }
        let seg_len = u64::from(u16::from_be_bytes([head[2], head[3]]));
        if seg_len < 2 || pos + 2 + seg_len > file_len {
            return Err(LocationError::Malformed("JPEG segment length"));
        }
        let body = pos + 4;
        let body_len = seg_len - 2;
        match marker {
            0xE1 => {
                let probe = read_at(file, body, body_len.min(XMP_EXTENSION_HEADER.len() as u64))?;
                if probe.starts_with(EXIF_HEADER) {
                    let base = body + EXIF_HEADER.len() as u64;
                    plan_tiff(file, base, body_len - EXIF_HEADER.len() as u64, plan)?;
                } else if probe.starts_with(XMP_HEADER) {
                    let offset = body + XMP_HEADER.len() as u64;
                    let packet = read_at(file, offset, body_len - XMP_HEADER.len() as u64)?;
                    plan_xmp(&packet, offset, plan)?;
                } else if probe.starts_with(XMP_EXTENSION_HEADER) {
                    let packet = read_at(file, body, body_len)?;
                    if xmp_mentions_location(&packet) {
                        return Err(LocationError::NotSupported(
                            "location data in an extended XMP packet",
                        ));
                    }
                }
            }
            0xED => {
                let data = read_at(file, body, body_len)?;
                if data.starts_with(PHOTOSHOP_HEADER) {
                    plan_photoshop(&data[PHOTOSHOP_HEADER.len()..], body + PHOTOSHOP_HEADER.len() as u64, plan)?;
                }
            }
            0xE2 if follow_mpf => {
                let data = read_at(file, body, body_len)?;
                if data.starts_with(MPF_HEADER) {
                    let base = body + MPF_HEADER.len() as u64;
                    more_images.extend(mpf_image_offsets(&data[MPF_HEADER.len()..], base));
                }
            }
            _ => {}
        }
        pos = body + body_len;
    }
    for offset in more_images {
        if offset + 4 <= file_len && read_at(file, offset, 2)? == [0xFF, 0xD8] {
            plan_jpeg(file, offset, file_len, plan, false)?;
        }
    }
    Ok(())
}

/// Absolute offsets of the images after the first in a Multi-Picture index
/// (`data` is the index's TIFF structure, located at `base` in the file).
/// A damaged index yields nothing: those images are then simply not read.
fn mpf_image_offsets(data: &[u8], base: u64) -> Vec<u64> {
    let Some(order) = ByteOrder::of(data) else {
        return Vec::new();
    };
    let u32_at = |at: usize| data.get(at..at + 4).map(|b| order.u32(b));
    let Some(ifd) = u32_at(4).map(|v| v as usize) else {
        return Vec::new();
    };
    let Some(count) = data.get(ifd..ifd + 2).map(|b| order.u16(b) as usize) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for index in 0..count.min(64) {
        let entry = ifd + 2 + index * 12;
        let Some(raw) = data.get(entry..entry + 12) else {
            break;
        };
        // MPEntry: 16 bytes per image; the image's offset is bytes 8..12.
        if order.u16(&raw[0..2]) != 0xB002 {
            continue;
        }
        let bytes = order.u32(&raw[4..8]) as usize;
        let at = order.u32(&raw[8..12]) as usize;
        for image in 0..bytes / 16 {
            if let Some(offset) = u32_at(at + image * 16 + 8) {
                if offset != 0 {
                    out.push(base + u64::from(offset));
                }
            }
        }
    }
    out
}

// ---- TIFF structure (a TIFF file, or the EXIF block of a JPEG) -------------

#[derive(Clone, Copy)]
enum ByteOrder {
    Little,
    Big,
}

impl ByteOrder {
    fn of(header: &[u8]) -> Option<Self> {
        match header.get(..2)? {
            b"II" => Some(Self::Little),
            b"MM" => Some(Self::Big),
            _ => None,
        }
    }
    fn u16(self, b: &[u8]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes([b[0], b[1]]),
            Self::Big => u16::from_be_bytes([b[0], b[1]]),
        }
    }
    fn u32(self, b: &[u8]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Self::Big => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        }
    }
    fn put_u16(self, value: u16) -> [u8; 2] {
        match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        }
    }
    #[cfg(test)]
    fn put_u32(self, value: u32) -> [u8; 4] {
        match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        }
    }
}

const TAG_GPS_IFD: u16 = 0x8825;
const TAG_XMP: u16 = 700;
const TAG_IPTC: u16 = 33723;
const TAG_PHOTOSHOP: u16 = 34377;

/// Bytes per value for TIFF field types 1..=12; 0 for an unknown type.
fn type_size(field_type: u16) -> u64 {
    match field_type {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

/// Plan a TIFF structure that starts at `base` and is `len` bytes long.
fn plan_tiff<R: Read + Seek>(file: &mut R, base: u64, len: u64, plan: &mut Plan) -> Result<()> {
    if len < 8 {
        return Err(LocationError::Malformed("TIFF header"));
    }
    let header = read_at(file, base, 8)?;
    let order = ByteOrder::of(&header).ok_or(LocationError::Malformed("TIFF byte order"))?;
    if order.u16(&header[2..4]) != 42 {
        return Err(LocationError::Malformed("TIFF magic number"));
    }
    let mut ifd = u64::from(order.u32(&header[4..8]));
    let mut seen: Vec<u64> = Vec::new();
    while ifd != 0 {
        if seen.len() >= MAX_IFDS || seen.contains(&ifd) {
            return Err(LocationError::Malformed("TIFF directory chain"));
        }
        seen.push(ifd);
        if ifd + 2 > len {
            return Err(LocationError::Malformed("TIFF directory offset"));
        }
        let count = order.u16(&read_at(file, base + ifd, 2)?) as usize;
        if count > MAX_IFD_ENTRIES {
            return Err(LocationError::Malformed("TIFF directory size"));
        }
        let table_len = 2 + count as u64 * 12 + 4;
        if ifd + table_len > len {
            return Err(LocationError::Malformed("TIFF directory runs past its block"));
        }
        let table = read_at(file, base + ifd, table_len)?;
        let mut gps_entry: Option<usize> = None;
        for index in 0..count {
            let entry = &table[2 + index * 12..2 + index * 12 + 12];
            let tag = order.u16(&entry[0..2]);
            let field_type = order.u16(&entry[2..4]);
            let value_count = u64::from(order.u32(&entry[4..8]));
            let value = u64::from(order.u32(&entry[8..12]));
            let bytes = type_size(field_type) * value_count;
            match tag {
                TAG_GPS_IFD => {
                    gps_entry = Some(index);
                    plan_gps_directory(file, base, len, value, order, plan)?;
                }
                TAG_XMP | TAG_IPTC | TAG_PHOTOSHOP if bytes > 4 => {
                    if value + bytes > len {
                        return Err(LocationError::Malformed("TIFF value runs past its block"));
                    }
                    let data = read_at(file, base + value, bytes)?;
                    match tag {
                        TAG_XMP => plan_xmp(&data, base + value, plan)?,
                        TAG_IPTC => plan_iptc(&data, base + value, plan)?,
                        _ => plan_photoshop(&data, base + value, plan)?,
                    }
                }
                _ => {}
            }
        }
        if let Some(index) = gps_entry {
            // Drop the pointer by closing the gap inside this table: one
            // entry fewer, the rest moved up, the same number of bytes.
            let mut patched = Vec::with_capacity(table.len());
            patched.extend_from_slice(&order.put_u16(count as u16 - 1));
            patched.extend_from_slice(&table[2..2 + index * 12]);
            patched.extend_from_slice(&table[2 + (index + 1) * 12..]);
            patched.extend_from_slice(&[0u8; 12]);
            plan.found.exif_gps = true;
            plan.patches.push(Patch {
                offset: base + ifd,
                bytes: patched,
            });
        }
        ifd = u64::from(order.u32(&table[table.len() - 4..]));
    }
    Ok(())
}

/// Zero a GPS directory and every value it stores outside its table, so the
/// coordinates are gone from the file and not merely unreachable.
fn plan_gps_directory<R: Read + Seek>(
    file: &mut R,
    base: u64,
    len: u64,
    gps: u64,
    order: ByteOrder,
    plan: &mut Plan,
) -> Result<()> {
    if gps == 0 || gps + 2 > len {
        return Err(LocationError::Malformed("GPS directory offset"));
    }
    let count = order.u16(&read_at(file, base + gps, 2)?) as usize;
    if count > MAX_IFD_ENTRIES {
        return Err(LocationError::Malformed("GPS directory size"));
    }
    let table_len = 2 + count as u64 * 12 + 4;
    if gps + table_len > len {
        return Err(LocationError::Malformed("GPS directory runs past its block"));
    }
    let table = read_at(file, base + gps, table_len)?;
    for index in 0..count {
        let entry = &table[2 + index * 12..2 + index * 12 + 12];
        let bytes = type_size(order.u16(&entry[2..4])) * u64::from(order.u32(&entry[4..8]));
        if bytes > 4 {
            let value = u64::from(order.u32(&entry[8..12]));
            if value + bytes > len || bytes > MAX_BLOCK {
                return Err(LocationError::Malformed("GPS value runs past its block"));
            }
            plan.patches.push(Patch {
                offset: base + value,
                bytes: vec![0u8; bytes as usize],
            });
        }
    }
    plan.patches.push(Patch {
        offset: base + gps,
        bytes: vec![0u8; table_len as usize],
    });
    Ok(())
}

// ---- Photoshop resources and IPTC -------------------------------------------

/// Plan the IPTC block inside a list of Photoshop image resources located
/// at `offset` in the file.
fn plan_photoshop(data: &[u8], offset: u64, plan: &mut Plan) -> Result<()> {
    let mut at = 0usize;
    while at + 12 <= data.len() && &data[at..at + 4] == b"8BIM" {
        let id = u16::from_be_bytes([data[at + 4], data[at + 5]]);
        // Pascal name, padded so that length byte plus name is even.
        let name_len = data[at + 6] as usize;
        let mut cursor = at + 6 + 1 + name_len;
        if (1 + name_len) % 2 == 1 {
            cursor += 1;
        }
        let Some(size) = data.get(cursor..cursor + 4) else {
            return Err(LocationError::Malformed("Photoshop resource"));
        };
        let size = u32::from_be_bytes([size[0], size[1], size[2], size[3]]) as usize;
        let start = cursor + 4;
        let Some(block) = data.get(start..start + size) else {
            return Err(LocationError::Malformed("Photoshop resource runs past its block"));
        };
        if id == 0x0404 {
            plan_iptc(block, offset + start as u64, plan)?;
        }
        at = start + size + size % 2;
    }
    Ok(())
}

/// IPTC record 2 datasets that name a place: content location code and
/// name, city, sublocation, province or state, country code and name.
const IPTC_LOCATION_DATASETS: [u8; 7] = [26, 27, 90, 92, 95, 100, 101];

/// Plan an IPTC block at `offset`: the place datasets are dropped, the rest
/// moved up, and the freed tail filled with zeros, which readers take as
/// the end of the block.
fn plan_iptc(block: &[u8], offset: u64, plan: &mut Plan) -> Result<()> {
    let mut kept: Vec<u8> = Vec::with_capacity(block.len());
    let mut removed = false;
    let mut at = 0usize;
    while at + 5 <= block.len() && block[at] == 0x1C {
        let record = block[at + 1];
        let dataset = block[at + 2];
        let size = u16::from_be_bytes([block[at + 3], block[at + 4]]);
        if size & 0x8000 != 0 {
            return Err(LocationError::NotSupported("IPTC extended dataset"));
        }
        let end = at + 5 + size as usize;
        if end > block.len() {
            return Err(LocationError::Malformed("IPTC dataset runs past its block"));
        }
        if record == 2 && IPTC_LOCATION_DATASETS.contains(&dataset) {
            removed = true;
        } else {
            kept.extend_from_slice(&block[at..end]);
        }
        at = end;
    }
    if removed {
        kept.resize(block.len(), 0);
        plan.found.iptc = true;
        plan.patches.push(Patch {
            offset,
            bytes: kept,
        });
    }
    Ok(())
}

// ---- XMP -------------------------------------------------------------------

/// The namespaces whose properties can hold a place, with the property
/// names: exact, or every name starting with the given prefix.
const XMP_LOCATION: [(&str, &[&str], &[&str]); 4] = [
    ("http://ns.adobe.com/exif/1.0/", &[], &["GPS"]),
    ("http://ns.adobe.com/photoshop/1.0/", &["City", "State", "Country"], &[]),
    (
        "http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/",
        &["Location", "CountryCode"],
        &[],
    ),
    (
        "http://iptc.org/std/Iptc4xmpExt/2008-02-29/",
        &["LocationCreated", "LocationShown"],
        &[],
    ),
];

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

/// The prefixes a packet binds to `uri` (`xmlns:prefix="uri"`).
fn xmp_prefixes(packet: &[u8], uri: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = find(packet, uri.as_bytes(), from) {
        from = at + uri.len();
        // ...xmlns:PREFIX="URI"
        if at < 2 || !matches!(packet[at - 1], b'"' | b'\'') || packet[at - 2] != b'=' {
            continue;
        }
        let name_end = at - 2;
        let mut name_start = name_end;
        while name_start > 0 && is_name_byte(packet[name_start - 1]) {
            name_start -= 1;
        }
        if name_start >= 6 && &packet[name_start - 6..name_start] == b"xmlns:" && name_start < name_end {
            out.push(packet[name_start..name_end].to_vec());
        }
    }
    out
}

/// A cheap test for an extended XMP packet, which cannot be edited in place.
fn xmp_mentions_location(packet: &[u8]) -> bool {
    [&b":GPSLatitude"[..], b":GPSLongitude", b":LocationCreated", b":LocationShown"]
        .iter()
        .any(|needle| find(packet, needle, 0).is_some())
}

/// The end of the tag that opens at `lt` (the index after its `>`), and
/// whether it closes itself. Quoted attribute values may contain `>`.
fn tag_end(packet: &[u8], lt: usize) -> Option<(usize, bool)> {
    let mut quote: Option<u8> = None;
    let mut at = lt + 1;
    while at < packet.len() {
        let byte = packet[at];
        match quote {
            Some(q) if byte == q => quote = None,
            Some(_) => {}
            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
            None if byte == b'>' => return Some((at + 1, packet[at - 1] == b'/')),
            None => {}
        }
        at += 1;
    }
    None
}

/// Plan an XMP packet located at `offset`: each location property, element
/// or attribute, is overwritten with spaces.
fn plan_xmp(packet: &[u8], offset: u64, plan: &mut Plan) -> Result<()> {
    if packet.contains(&0) {
        // UTF-16 or UTF-32. Rare, and not searchable as bytes.
        let trimmed = packet.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1);
        if packet[..trimmed].contains(&0) {
            return Err(LocationError::NotSupported("XMP that is not UTF-8"));
        }
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (uri, exact, starting) in XMP_LOCATION {
        for prefix in xmp_prefixes(packet, uri) {
            let mut needle = prefix.clone();
            needle.push(b':');
            let mut from = 0;
            while let Some(at) = find(packet, &needle, from) {
                let name_start = at + needle.len();
                let mut name_end = name_start;
                while name_end < packet.len() && is_name_byte(packet[name_end]) {
                    name_end += 1;
                }
                from = name_end.max(at + 1);
                let name = &packet[name_start..name_end];
                let wanted = exact.iter().any(|n| n.as_bytes() == name)
                    || starting.iter().any(|n| name.starts_with(n.as_bytes()));
                // The prefix must stand alone, not end a longer name.
                if !wanted || at == 0 || is_name_byte(packet[at - 1]) || packet[at - 1] == b':' {
                    continue;
                }
                let range = if packet[at - 1] == b'<' {
                    element_range(packet, at - 1, &packet[at..name_end])
                } else if packet[at - 1].is_ascii_whitespace() {
                    attribute_range(packet, at, name_end)
                } else {
                    None
                };
                if let Some((start, end)) = range {
                    ranges.push((start, end));
                    from = from.max(end);
                }
            }
        }
    }
    if ranges.is_empty() {
        return Ok(());
    }
    plan.found.xmp = true;
    for (start, end) in ranges {
        plan.patches.push(Patch {
            offset: offset + start as u64,
            bytes: vec![b' '; end - start],
        });
    }
    Ok(())
}

/// The whole element that opens at `lt` with the qualified name `name`,
/// through its closing tag.
fn element_range(packet: &[u8], lt: usize, name: &[u8]) -> Option<(usize, usize)> {
    let (open_end, self_closing) = tag_end(packet, lt)?;
    if self_closing {
        return Some((lt, open_end));
    }
    let mut open = Vec::with_capacity(name.len() + 1);
    open.push(b'<');
    open.extend_from_slice(name);
    let mut close = Vec::with_capacity(name.len() + 2);
    close.extend_from_slice(b"</");
    close.extend_from_slice(name);
    let mut depth = 1usize;
    let mut at = open_end;
    while at < packet.len() {
        let next_close = find(packet, &close, at)?;
        // Count the same element opening again before that close.
        let mut scan = at;
        while let Some(nested) = find(&packet[..next_close], &open, scan) {
            scan = nested + open.len();
            if packet.get(scan).is_some_and(|b| !is_name_byte(*b)) {
                let (_, nested_self_closing) = tag_end(packet, nested)?;
                if !nested_self_closing {
                    depth += 1;
                }
            }
        }
        let after_name = next_close + close.len();
        if packet.get(after_name).is_some_and(|b| is_name_byte(*b)) {
            // `</name` was the start of a longer name.
            at = after_name;
            continue;
        }
        let (close_end, _) = tag_end(packet, next_close)?;
        depth -= 1;
        if depth == 0 {
            return Some((lt, close_end));
        }
        at = close_end;
    }
    None
}

/// The attribute `name="value"` whose name spans `start..name_end`.
fn attribute_range(packet: &[u8], start: usize, name_end: usize) -> Option<(usize, usize)> {
    let mut at = name_end;
    while packet.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
        at += 1;
    }
    if packet.get(at) != Some(&b'=') {
        return None;
    }
    at += 1;
    while packet.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
        at += 1;
    }
    let quote = *packet.get(at).filter(|b| matches!(b, b'"' | b'\''))?;
    let close = find(packet, &[quote], at + 1)?;
    Some((start, close + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A little- or big-endian TIFF structure: IFD0 with Make, Model and a
    /// GPS pointer, then the GPS directory with latitude and longitude.
    fn exif_tiff(big_endian: bool, extra_ifd0: &[(u16, u16, u32, Vec<u8>)]) -> Vec<u8> {
        let order = if big_endian { ByteOrder::Big } else { ByteOrder::Little };
        let mut out = Vec::new();
        out.extend_from_slice(if big_endian { b"MM" } else { b"II" });
        out.extend_from_slice(&order.put_u16(42));
        out.extend_from_slice(&order.put_u32(8));
        // IFD0: Make (inline), Model (out of line), GPS pointer, extras.
        let entries = 3 + extra_ifd0.len();
        let ifd0_len = 2 + entries * 12 + 4;
        let model_at = 8 + ifd0_len;
        let model = b"Example Camera\0";
        let mut extra_at = model_at + model.len();
        let mut extra_offsets = Vec::new();
        for (_, _, _, data) in extra_ifd0 {
            extra_offsets.push(extra_at);
            extra_at += data.len();
        }
        let gps_at = extra_at;
        let entry = |tag: u16, ty: u16, count: u32, value: [u8; 4]| {
            let mut e = Vec::new();
            e.extend_from_slice(&order.put_u16(tag));
            e.extend_from_slice(&order.put_u16(ty));
            e.extend_from_slice(&order.put_u32(count));
            e.extend_from_slice(&value);
            e
        };
        out.extend_from_slice(&order.put_u16(entries as u16));
        out.extend(entry(0x010F, 2, 4, *b"Cam\0"));
        out.extend(entry(0x0110, 2, model.len() as u32, order.put_u32(model_at as u32)));
        for ((tag, ty, count, _), at) in extra_ifd0.iter().zip(&extra_offsets) {
            out.extend(entry(*tag, *ty, *count, order.put_u32(*at as u32)));
        }
        out.extend(entry(TAG_GPS_IFD, 4, 1, order.put_u32(gps_at as u32)));
        out.extend_from_slice(&order.put_u32(0));
        out.extend_from_slice(model);
        for (_, _, _, data) in extra_ifd0 {
            out.extend_from_slice(data);
        }
        assert_eq!(out.len(), gps_at);
        // GPS IFD: LatitudeRef "N", Latitude 48/1 51/1 30/1, LongitudeRef "E",
        // Longitude 2/1 21/1 3/1.
        let gps_len = 2 + 4 * 12 + 4;
        let lat_at = gps_at + gps_len;
        let lon_at = lat_at + 24;
        out.extend_from_slice(&order.put_u16(4));
        out.extend(entry(1, 2, 2, *b"N\0\0\0"));
        out.extend(entry(2, 5, 3, order.put_u32(lat_at as u32)));
        out.extend(entry(3, 2, 2, *b"E\0\0\0"));
        out.extend(entry(4, 5, 3, order.put_u32(lon_at as u32)));
        out.extend_from_slice(&order.put_u32(0));
        for value in [48u32, 1, 51, 1, 30, 1, 2, 1, 21, 1, 3, 1] {
            out.extend_from_slice(&order.put_u32(value));
        }
        out
    }

    const XMP: &str = concat!(
        "<?xpacket begin=\"\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>",
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">",
        "<rdf:Description rdf:about=\"\" xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" ",
        "xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" ",
        "xmlns:Iptc4xmpExt=\"http://iptc.org/std/Iptc4xmpExt/2008-02-29/\" ",
        "exif:GPSLatitude=\"48,51.5N\" exif:GPSLongitude=\"2,21.05E\" photoshop:City=\"Paris\" photoshop:Headline=\"Tower > river\">",
        "<exif:GPSAltitude>35/1</exif:GPSAltitude><exif:ExposureTime>1/250</exif:ExposureTime>",
        "<dc:title>Holiday</dc:title><photoshop:Country>France</photoshop:Country>",
        "<Iptc4xmpExt:LocationCreated><rdf:Bag><rdf:li rdf:parseType=\"Resource\">",
        "<Iptc4xmpExt:City>Paris</Iptc4xmpExt:City></rdf:li></rdf:Bag></Iptc4xmpExt:LocationCreated>",
        "</rdf:Description></rdf:RDF></x:xmpmeta>                    <?xpacket end=\"w\"?>"
    );

    /// IPTC block: caption (kept), city, country (removed), keyword (kept).
    fn iptc() -> Vec<u8> {
        let mut out = Vec::new();
        for (dataset, data) in [(120u8, &b"A caption"[..]), (90, b"Paris"), (101, b"France"), (25, b"holiday")] {
            out.extend_from_slice(&[0x1C, 2, dataset]);
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    fn photoshop(iptc: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        // A resource before it, with an odd-sized body to exercise padding.
        out.extend_from_slice(b"8BIM\x03\xED\0\0\0\0\0\x03abc\0");
        out.extend_from_slice(b"8BIM\x04\x04\0\0");
        out.extend_from_slice(&(iptc.len() as u32).to_be_bytes());
        out.extend_from_slice(iptc);
        if iptc.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, marker];
        out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    const SCAN: &[u8] = &[0xFF, 0xDA, 0x00, 0x02, 0x12, 0x34, 0x56, 0xFF, 0x00, 0x78, 0xFF, 0xD9];

    fn jpeg(exif: &[u8], xmp: &str, iptc: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        out.extend(segment(0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0"));
        out.extend(segment(0xE1, &[EXIF_HEADER, exif].concat()));
        out.extend(segment(0xE1, &[XMP_HEADER, xmp.as_bytes()].concat()));
        out.extend(segment(0xED, &[PHOTOSHOP_HEADER, &photoshop(iptc)].concat()));
        out.extend(segment(0xDB, &[0u8; 65]));
        out.extend_from_slice(SCAN);
        out
    }

    fn apply(bytes: &[u8]) -> (Vec<u8>, LocationFound) {
        let plan = plan(&mut Cursor::new(bytes)).expect("plan");
        let mut out = bytes.to_vec();
        for patch in &plan.patches {
            let at = patch.offset as usize;
            out[at..at + patch.bytes.len()].copy_from_slice(&patch.bytes);
        }
        (out, plan.found)
    }

    fn exif_fields(bytes: &[u8]) -> Vec<(String, String)> {
        let parsed = exif::Reader::new()
            .read_from_container(&mut Cursor::new(bytes))
            .expect("the edited file still parses");
        parsed
            .fields()
            .map(|f| (f.tag.to_string(), f.display_value().to_string()))
            .collect()
    }

    #[test]
    fn a_jpeg_loses_every_kind_of_location_and_nothing_else() {
        for big_endian in [false, true] {
            let before = jpeg(&exif_tiff(big_endian, &[]), XMP, &iptc());
            let fields = exif_fields(&before);
            assert!(fields.iter().any(|(tag, _)| tag == "GPSLatitude"), "{fields:?}");

            let (after, found) = apply(&before);
            assert_eq!(
                found,
                LocationFound {
                    exif_gps: true,
                    xmp: true,
                    iptc: true
                }
            );
            // Same size, and the image data byte for byte.
            assert_eq!(after.len(), before.len());
            assert!(after.ends_with(SCAN));
            let scan_at = before.len() - SCAN.len() - 69;
            assert_eq!(after[scan_at..], before[scan_at..]);

            // An independent EXIF reader sees the camera, and no GPS.
            let fields = exif_fields(&after);
            assert!(!fields.iter().any(|(tag, _)| tag.starts_with("GPS")), "{fields:?}");
            assert!(fields.iter().any(|(tag, value)| tag == "Model" && value.contains("Example Camera")));
            assert!(fields.iter().any(|(tag, _)| tag == "Make"));
            // The coordinates are gone from the bytes, not only unlinked.
            let text = String::from_utf8_lossy(&after);
            for gone in ["48,51.5N", "2,21.05E", "Paris", "France", "GPSAltitude", "LocationCreated"] {
                assert!(!text.contains(gone), "{gone} survived");
            }
            for kept in ["A caption", "holiday", "Tower > river", "<dc:title>Holiday</dc:title>", "ExposureTime>1/250"] {
                assert!(text.contains(kept), "{kept} was lost");
            }
            // A second pass finds nothing to do.
            let again = plan(&mut Cursor::new(&after)).unwrap();
            assert!(!again.found.any());
            assert!(again.patches.is_empty());
        }
    }

    #[test]
    fn a_tiff_file_is_handled_through_its_own_directories() {
        let xmp = XMP.as_bytes().to_vec();
        let iptc_block = iptc();
        let irb = photoshop(&iptc());
        let before = exif_tiff(
            false,
            &[
                (TAG_XMP, 1, xmp.len() as u32, xmp),
                (TAG_IPTC, 7, iptc_block.len() as u32, iptc_block),
                (TAG_PHOTOSHOP, 1, irb.len() as u32, irb),
            ],
        );
        let (after, found) = apply(&before);
        assert_eq!(
            found,
            LocationFound {
                exif_gps: true,
                xmp: true,
                iptc: true
            }
        );
        assert_eq!(after.len(), before.len());
        let text = String::from_utf8_lossy(&after);
        assert!(!text.contains("Paris") && !text.contains("France") && !text.contains("48,51.5N"));
        assert!(text.contains("A caption") && text.contains("Example Camera"));
        assert!(!plan(&mut Cursor::new(&after)).unwrap().found.any());
    }

    #[test]
    fn a_photo_without_location_plans_nothing() {
        // No GPS pointer: IFD0 with Make only.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II*\0\x08\0\0\0\x01\0");
        tiff.extend_from_slice(&[0x0F, 0x01, 2, 0, 4, 0, 0, 0, b'C', b'a', b'm', 0]);
        tiff.extend_from_slice(&[0, 0, 0, 0]);
        let clean_xmp = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:title>GPS coordinates of Paris</dc:title></rdf:Description></rdf:RDF></x:xmpmeta>";
        let mut clean_iptc = vec![0x1C, 2, 120, 0, 5];
        clean_iptc.extend_from_slice(b"Paris");
        let bytes = jpeg(&tiff, clean_xmp, &clean_iptc);
        let plan = plan(&mut Cursor::new(&bytes)).unwrap();
        // A caption or a title that merely names a place is not location data.
        assert!(!plan.found.any());
        assert!(plan.patches.is_empty());
    }

    #[test]
    fn what_cannot_be_edited_is_refused_not_half_done() {
        assert!(matches!(
            plan(&mut Cursor::new(b"II+\0\x08\0\0\0\0\0\0\0\0\0\0\0")),
            Err(LocationError::NotSupported("BigTIFF"))
        ));
        assert!(matches!(
            plan(&mut Cursor::new(b"\x89PNG\r\n\x1a\n")),
            Err(LocationError::NotSupported(_))
        ));
        // A GPS pointer aimed outside the block: nothing is planned.
        let mut tiff = exif_tiff(false, &[]);
        let pointer = tiff
            .windows(2)
            .position(|w| w == TAG_GPS_IFD.to_le_bytes())
            .unwrap();
        tiff[pointer + 8..pointer + 12].copy_from_slice(&0x00FF_FFFFu32.to_le_bytes());
        assert!(matches!(
            plan(&mut Cursor::new(jpeg(&tiff, XMP, &iptc()))),
            Err(LocationError::Malformed(_))
        ));
        // Location inside an extended XMP packet cannot be edited in place.
        let mut bytes = vec![0xFF, 0xD8];
        let mut extended = XMP_EXTENSION_HEADER.to_vec();
        extended.extend_from_slice(&[b'0'; 32]);
        extended.extend_from_slice(&[0, 0, 0, 40, 0, 0, 0, 0]);
        extended.extend_from_slice(b"<a exif:GPSLatitude=\"1,2N\"/>");
        bytes.extend(segment(0xE1, &extended));
        bytes.extend_from_slice(SCAN);
        assert!(matches!(
            plan(&mut Cursor::new(bytes)),
            Err(LocationError::NotSupported(_))
        ));
    }

    #[test]
    fn a_second_image_in_a_multi_picture_file_is_cleaned_too() {
        // First image, then a second whole JPEG with its own GPS, found
        // through the Multi-Picture index of the first.
        let second = jpeg(&exif_tiff(false, &[]), "", &[]);
        let mut first = vec![0xFF, 0xD8];
        first.extend(segment(0xE1, &[EXIF_HEADER, &exif_tiff(false, &[])].concat()));
        // MPF: TIFF header, one IFD with MPEntry (two 16-byte entries).
        let mpf_base = first.len() + 4 + MPF_HEADER.len();
        let mut mpf = b"II*\0\x08\0\0\0\x01\0".to_vec();
        mpf.extend_from_slice(&[0x02, 0xB0, 7, 0, 32, 0, 0, 0, 26, 0, 0, 0]);
        mpf.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(mpf.len(), 26);
        mpf.extend_from_slice(&[0u8; 16]);
        let mut entry = [0u8; 16];
        let mpf_segment_len = 4 + MPF_HEADER.len() + 26 + 32;
        let second_at = first.len() + mpf_segment_len + SCAN.len();
        entry[8..12].copy_from_slice(&((second_at - mpf_base) as u32).to_le_bytes());
        mpf.extend_from_slice(&entry);
        first.extend(segment(0xE2, &[MPF_HEADER, &mpf].concat()));
        first.extend_from_slice(SCAN);
        assert_eq!(first.len(), second_at);
        first.extend_from_slice(&second);

        let (after, found) = apply(&first);
        assert!(found.exif_gps);
        assert_eq!(after.len(), first.len());
        // Both images parse and neither has GPS.
        for image in [&after[..second_at], &after[second_at..]] {
            assert!(!exif_fields(image).iter().any(|(tag, _)| tag.starts_with("GPS")));
        }
    }

    #[test]
    fn candidates_are_named_by_extension() {
        for name in ["a.jpg", "B.JPEG", "c.tif", "d.TIFF", "e.jpe"] {
            assert!(is_location_candidate(name), "{name}");
        }
        for name in ["a.png", "b.heic", "jpg", "c.jpg.txt", ""] {
            assert!(!is_location_candidate(name), "{name}");
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferail-location-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_file_is_edited_in_place_and_a_clean_one_is_not_written() {
        let dir = scratch("file");
        let photo = dir.join("photo.jpg");
        let before = jpeg(&exif_tiff(false, &[]), XMP, &iptc());
        fs::write(&photo, &before).unwrap();
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&photo).unwrap().ino()
        };

        let removed = remove_location_data(&photo).unwrap();
        assert!(removed.exif_gps && removed.xmp && removed.iptc);
        let after = fs::read(&photo).unwrap();
        assert_eq!(after.len(), before.len());
        assert!(!location_data_in(&photo).unwrap().any());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&photo).unwrap().ino(), inode, "edited in place");
        }
        // No backup left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        // Clean now: a second run reports nothing and does not write.
        let modified = fs::metadata(&photo).unwrap().modified().unwrap();
        assert!(!remove_location_data(&photo).unwrap().any());
        assert_eq!(fs::metadata(&photo).unwrap().modified().unwrap(), modified);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_is_handled_with_everything_underneath() {
        let dir = scratch("tree");
        fs::create_dir_all(dir.join("album/2026")).unwrap();
        let located = jpeg(&exif_tiff(false, &[]), XMP, &iptc());
        let clean = apply(&located).0;
        fs::write(dir.join("album/a.jpg"), &located).unwrap();
        fs::write(dir.join("album/2026/b.JPG"), &located).unwrap();
        fs::write(dir.join("album/2026/clean.jpeg"), &clean).unwrap();
        fs::write(dir.join("album/2026/broken.jpg"), b"\xFF\xD8\x00\x00not a jpeg").unwrap();
        fs::write(dir.join("album/notes.txt"), b"48,51.5N").unwrap();
        fs::write(dir.join("single.tif"), exif_tiff(true, &[])).unwrap();

        let progress = LocationProgress::default();
        let mut failures = Vec::new();
        remove_location_data_under(
            &[dir.join("album"), dir.join("single.tif")],
            &AtomicBool::new(false),
            &progress,
            |path, error| failures.push((path, error.to_string())),
        );
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        assert_eq!(get(&progress.examined), 5);
        assert_eq!(get(&progress.cleaned), 3);
        assert_eq!(get(&progress.clean_already), 1);
        assert_eq!(get(&progress.failed), 1);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].0.ends_with("broken.jpg"));
        for photo in ["album/a.jpg", "album/2026/b.JPG", "single.tif"] {
            assert!(!location_data_in(&dir.join(photo)).unwrap().any(), "{photo}");
        }
        // A file that is not a photo is never opened for writing.
        assert_eq!(fs::read(dir.join("album/notes.txt")).unwrap(), b"48,51.5N");
        let _ = fs::remove_dir_all(&dir);
    }
}
