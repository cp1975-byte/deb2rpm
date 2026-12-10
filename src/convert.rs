//! Turns a Debian package (.deb) into a Fedora package (.rpm).
//!
//! Steps: read the .deb's control files and file list, unpack its files into a
//! temporary folder, look inside every program and library for the shared
//! libraries it needs, translate those into Fedora-style dependencies, and
//! write an .rpm with the same files, permissions and links.
//!
//! The .deb is untrusted: nothing in it is run, and no name or path in it may
//! lead outside the temporary folder.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What the conversion reports while it works.
pub trait Progress: Send {
    fn stage(&self, text: &str, fraction: f32);
    fn log(&self, text: &str);
}

#[derive(Clone, Debug, Default)]
pub struct DebInfo {
    pub fields: BTreeMap<String, String>,
    /// Settings files the person may edit (`conffiles`).
    pub conffiles: BTreeSet<String>,
    /// Install scripts the .deb has (`postinst`...) and their text. Never run here.
    pub scripts: BTreeMap<String, String>,
}

impl DebInfo {
    pub fn get(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or("")
    }
    pub fn depends(&self) -> Vec<String> {
        ["Pre-Depends", "Depends"]
            .iter()
            .flat_map(|k| self.get(k).split(','))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub rpm_path: PathBuf,
    pub file_count: usize,
    pub dir_count: usize,
    pub link_count: usize,
    pub requires: Vec<String>,
    pub recommends: Vec<String>,
    pub suggests: Vec<String>,
    /// What the person should know before installing.
    pub warnings: Vec<String>,
    pub size_bytes: u64,
}

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(ctx: &str) -> impl Fn(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}

// ---------------------------------------------------------------- reading the .deb

/// Read one member (e.g. `control.tar.xz`) of the .deb's `ar` container as a stream.
fn with_member<T>(deb: &Path, prefix: &str, f: impl FnOnce(Box<dyn Read + '_>) -> Res<T>) -> Res<T> {
    let file = fs::File::open(deb).map_err(err("Couldn't open the .deb"))?;
    let mut archive = ar::Archive::new(std::io::BufReader::new(file));
    while let Some(entry) = archive.next_entry() {
        let entry = entry.map_err(err("This doesn't look like a .deb, or it's damaged"))?;
        let name = String::from_utf8_lossy(entry.header().identifier()).trim_end_matches('/').to_string();
        let Some(kind) = name.strip_prefix(prefix) else { continue };
        let reader: Box<dyn Read> = match kind {
            "" => Box::new(entry),
            ".gz" => Box::new(flate2::read::MultiGzDecoder::new(entry)),
            ".xz" => Box::new(liblzma::read::XzDecoder::new_multi_decoder(entry)),
            ".lzma" => {
                let stream = liblzma::stream::Stream::new_lzma_decoder(u64::MAX).map_err(err("lzma"))?;
                Box::new(liblzma::read::XzDecoder::new_stream(entry, stream))
            }
            ".bz2" => Box::new(bzip2::read::MultiBzDecoder::new(entry)),
            ".zst" => {
                let mut d = zstd::stream::read::Decoder::new(entry).map_err(err("zstd"))?;
                d.window_log_max(31).map_err(err("zstd"))?;
                Box::new(d)
            }
            _ => return Err(format!("This .deb uses a kind of compression the converter doesn't know ({name}).")),
        };
        return f(reader);
    }
    Err(format!("This doesn't look like a .deb: its {prefix} part is missing"))
}

/// Read the package's control files (name, version, dependencies...).
pub fn read_info(deb: &Path) -> Res<DebInfo> {
    with_member(deb, "control.tar", |reader| {
        let mut tar = tar::Archive::new(reader);
        let mut info = DebInfo::default();
        for entry in tar.entries().map_err(err("control"))? {
            let mut entry = entry.map_err(err("control"))?;
            let path = entry.path().map_err(err("control"))?.to_string_lossy().to_string();
            let name = path.trim_start_matches("./").to_string();
            match name.as_str() {
                "control" | "conffiles" => {
                    let mut bytes = Vec::new();
                    entry.by_ref().take(4 << 20).read_to_end(&mut bytes).map_err(err("control"))?;
                    let text = String::from_utf8_lossy(&bytes);
                    if name == "control" {
                        info.fields = parse_control(&text);
                    } else {
                        info.conffiles = text.lines().map(|l| usr_merge(l.trim())).collect();
                    }
                }
                "preinst" | "postinst" | "prerm" | "postrm" => {
                    let mut bytes = Vec::new();
                    entry.by_ref().take(1 << 20).read_to_end(&mut bytes).map_err(err("control"))?;
                    info.scripts.insert(name, String::from_utf8_lossy(&bytes).to_string());
                }
                _ => {}
            }
        }
        if info.fields.is_empty() {
            return Err("The .deb has no control file".into());
        }
        Ok(info)
    })
}

fn parse_control(text: &str) -> BTreeMap<String, String> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut last: Option<String> = None;
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(k) = &last {
                let v = fields.entry(k.clone()).or_default();
                v.push('\n');
                // A lone "." stands for an empty line.
                v.push_str(if line.trim() == "." { "" } else { line.trim() });
            }
        } else if let Some((k, v)) = line.split_once(':') {
            // Old packages write field names in odd capitals.
            let words: Vec<String> = k
                .trim()
                .split('-')
                .map(|w| w.get(..1).unwrap_or("").to_ascii_uppercase() + &w.get(1..).unwrap_or("").to_ascii_lowercase())
                .collect();
            let key = words.join("-");
            fields.insert(key.clone(), v.trim().to_string());
            last = Some(key);
        }
    }
    fields
}

/// Package names become file and folder names, so only Debian's own alphabet is accepted.
fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "+-._".contains(c))
}

/// `2:1.4~rc1-3ubuntu1` → (epoch 2, version `1.4~rc1`, release `3ubuntu1`).
fn split_version(text: &str) -> Res<(Option<u32>, String, String)> {
    let bad = || format!("The converter doesn't understand this version: {text}");
    let (epoch, rest) = match text.split_once(':') {
        Some((e, r)) => (Some(e.parse::<u32>().map_err(|_| bad())?), r),
        None => (None, text),
    };
    let (version, release) = rest.rsplit_once('-').unwrap_or((rest, "1"));
    // RPM doesn't allow '-' inside either part.
    let (version, release) = (version.replace('-', "."), release.to_string());
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || ".+~_".contains(c));
    if !ok(&version) || !ok(&release) {
        return Err(bad());
    }
    Ok((epoch, version, release))
}

/// A path from inside the .deb, made relative. Refuses anything that climbs out.
fn safe_relative(path: &str) -> Res<String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.contains(&"..") {
        return Err(format!("Unsafe path in the .deb: {path}"));
    }
    Ok(parts.join("/"))
}

/// On Fedora `/bin`, `/sbin` and `/lib*` are links into `/usr`.
fn usr_merge(dest: &str) -> String {
    for top in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
        if dest == top || dest.strip_prefix(top).is_some_and(|r| r.starts_with('/')) {
            return format!("/usr{dest}");
        }
    }
    dest.to_string()
}

/// Where a relative link really points, as an absolute path.
fn absolute_link(link: &str, target: &str) -> String {
    let mut parts: Vec<&str> = link.split('/').filter(|p| !p.is_empty()).collect();
    parts.pop();
    for p in target.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

#[derive(Debug)]
enum Kind {
    File,
    Dir,
    Link(String),
}

struct Entry {
    /// Absolute path once installed, e.g. `/opt/bitwig-studio/bin/bitwig.jar`.
    dest: String,
    /// Its unpacked copy, for files.
    src: PathBuf,
    mode: u32,
    kind: Kind,
}

impl Entry {
    fn file_name(&self) -> &str {
        self.dest.rsplit('/').next().unwrap_or("")
    }
}

/// Files that only mean something to Debian's own tools.
fn debian_only(dest: &str) -> bool {
    ["/etc/apt/", "/usr/share/lintian/", "/usr/share/bug/"].iter().any(|p| dest.starts_with(p))
}

/// Unpack the .deb's files into `staging` and list them.
fn unpack_data(deb: &Path, staging: &Path, progress: &dyn Progress, warnings: &mut Vec<String>) -> Res<Vec<Entry>> {
    with_member(deb, "data.tar", |reader| {
        let mut tar = tar::Archive::new(reader);
        let mut out = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut other_owner = false;
        for (i, entry) in tar.entries().map_err(err("data"))?.enumerate() {
            let mut entry = entry.map_err(err("The .deb is damaged"))?;
            let raw = String::from_utf8(entry.path_bytes().to_vec())
                .map_err(|_| "The .deb has a file name that isn't valid text".to_string())?;
            let rel = safe_relative(&raw)?;
            if rel.is_empty() {
                continue;
            }
            let original = format!("/{rel}");
            let dest = usr_merge(&original);
            let mode = entry.header().mode().map_err(err("data"))?;
            let src = staging.join(&rel);
            let link_target = |entry: &tar::Entry<'_, _>| -> Res<String> {
                Ok(entry.link_name().map_err(err("data"))?.map(|p| p.to_string_lossy().to_string()).unwrap_or_default())
            };
            let kind = match entry.header().entry_type() {
                tar::EntryType::Directory => Kind::Dir,
                tar::EntryType::Symlink => {
                    let mut target = link_target(&entry)?;
                    if dest != original && target.starts_with("..") {
                        target = absolute_link(&original, &target);
                    }
                    if usr_merge(&target) == dest {
                        continue; // /lib/x -> /usr/lib/x: the same file on Fedora
                    }
                    Kind::Link(target)
                }
                t @ (tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::Link) => {
                    if let Some(parent) = src.parent() {
                        fs::create_dir_all(parent).map_err(err("temporary folder"))?;
                    }
                    if t == tar::EntryType::Link {
                        // Hard link: store it as its own copy of the target's bytes.
                        let target = safe_relative(&link_target(&entry)?)?;
                        fs::copy(staging.join(target), &src).map_err(err("The .deb is damaged"))?;
                    } else {
                        let mut f = fs::File::create(&src).map_err(err("temporary folder"))?;
                        std::io::copy(&mut entry, &mut f).map_err(err("while unpacking"))?;
                    }
                    Kind::File
                }
                other => {
                    progress.log(&format!("Skipped (type {other:?}): {dest}"));
                    continue;
                }
            };
            if i % 200 == 0 {
                progress.stage("Unpacking…", 0.05 + 0.25 * (i as f32 / 5000.0).min(1.0));
            }
            if debian_only(&dest) {
                progress.log(&format!("Skipped (only useful on Debian): {dest}"));
                continue;
            }
            if !seen.insert(dest.clone()) {
                if !matches!(kind, Kind::Dir) {
                    progress.log(&format!("Skipped (repeated): {dest}"));
                }
                continue;
            }
            other_owner |= entry.header().uid().unwrap_or(0) != 0 || entry.header().gid().unwrap_or(0) != 0;
            out.push(Entry { dest, src, mode, kind });
        }
        if other_owner {
            warnings.push("Some files belonged to another system user; in the .rpm they all belong to root.".into());
        }
        Ok(out)
    })
}

// ---------------------------------------------------------------- reading programs (ELF)

/// Libraries an ELF program or library asks the system for (its DT_NEEDED list),
/// plus its own name (DT_SONAME) and what processor it is for.
pub struct ElfLinks {
    pub is_64: bool,
    pub machine: u16,
    pub needed: Vec<String>,
    pub soname: Option<String>,
    /// Versions asked of each library, e.g. (`libc.so.6`, `GLIBC_2.35`).
    pub versions: Vec<(String, String)>,
}

pub fn read_elf_links(path: &Path) -> Option<ElfLinks> {
    let mut f = fs::File::open(path).ok()?;
    let mut ident = [0u8; 16];
    f.read_exact(&mut ident).ok()?;
    if &ident[..4] != b"\x7fELF" || ident[5] != 1 {
        return None; // not ELF, or not little-endian
    }
    let is_64 = ident[4] == 2;
    let len = f.metadata().ok()?.len();
    let read_at = |f: &mut fs::File, off: u64, n: usize| -> Option<Vec<u8>> {
        if off.checked_add(n as u64)? > len {
            return None;
        }
        f.seek(SeekFrom::Start(off)).ok()?;
        let mut b = vec![0u8; n];
        f.read_exact(&mut b).ok()?;
        Some(b)
    };
    let u16le = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as u64;
    let u32le = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64;
    let u64le = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let hdr = read_at(&mut f, 0, if is_64 { 64 } else { 52 })?;
    let mut found = ElfLinks { is_64, machine: u16le(&hdr, 0x12) as u16, needed: vec![], soname: None, versions: vec![] };
    let (shoff, shentsize, shnum) = if is_64 {
        (u64le(&hdr, 0x28), u16le(&hdr, 0x3A), u16le(&hdr, 0x3C))
    } else {
        (u32le(&hdr, 0x20), u16le(&hdr, 0x2E), u16le(&hdr, 0x30))
    };
    if shoff == 0 || shnum == 0 || shnum > 4096 || shentsize < if is_64 { 64 } else { 40 } {
        return Some(found);
    }
    let shdrs = read_at(&mut f, shoff, (shentsize * shnum) as usize)?;
    // (type, offset, size, link)
    let sec = |i: u64| -> (u64, u64, u64, u64) {
        let b = &shdrs[(i * shentsize) as usize..];
        if is_64 {
            (u32le(b, 4), u64le(b, 0x18), u64le(b, 0x20), u32le(b, 0x28))
        } else {
            (u32le(b, 4), u32le(b, 0x10), u32le(b, 0x14), u32le(b, 0x18))
        }
    };
    for i in 0..shnum {
        let (ty, off, size, link) = sec(i);
        let (is_dynamic, is_verneed) = (ty == 6, ty == 0x6fff_fffe); // SHT_DYNAMIC, SHT_GNU_verneed
        if !(is_dynamic || is_verneed) || link >= shnum || size > 1 << 24 {
            continue;
        }
        let data = read_at(&mut f, off, size as usize)?;
        let (_, str_off, str_size, _) = sec(link);
        if str_size > 1 << 26 {
            continue;
        }
        let strtab = read_at(&mut f, str_off, str_size as usize)?;
        let name_at = |o: u64| -> Option<String> {
            let rest = strtab.get(o as usize..)?;
            let end = rest.iter().position(|&c| c == 0)?;
            Some(String::from_utf8_lossy(&rest[..end]).to_string())
        };
        if is_verneed {
            // A list of libraries, each followed by the versions asked of it.
            let field = |at: u64, o: u64, n: usize| -> Option<u64> {
                let b = data.get((at + o) as usize..)?.get(..n)?;
                Some(if n == 2 { u16le(b, 0) } else { u32le(b, 0) })
            };
            let mut at = 0u64;
            for _ in 0..4096 {
                let (Some(count), Some(file), Some(first), Some(next)) =
                    (field(at, 2, 2), field(at, 4, 4), field(at, 8, 4), field(at, 12, 4))
                else {
                    break;
                };
                let mut aux = at + first;
                for _ in 0..count.min(4096) {
                    let (Some(name), Some(step)) = (field(aux, 8, 4), field(aux, 12, 4)) else { break };
                    if let (Some(lib), Some(version)) = (name_at(file), name_at(name)) {
                        found.versions.push((lib, version));
                    }
                    if step == 0 {
                        break;
                    }
                    aux += step;
                }
                if next == 0 {
                    break;
                }
                at += next;
            }
            continue;
        }
        for chunk in data.chunks_exact(if is_64 { 16 } else { 8 }) {
            let (tag, val) = if is_64 { (u64le(chunk, 0), u64le(chunk, 8)) } else { (u32le(chunk, 0), u32le(chunk, 4)) };
            match tag {
                0 => break,
                1 => found.needed.extend(name_at(val)), // DT_NEEDED
                14 => found.soname = name_at(val),      // DT_SONAME
                _ => {}
            }
        }
    }
    Some(found)
}

// ---------------------------------------------------------------- dependencies

/// The processor a package is for.
struct Arch {
    rpm: &'static str,
    is_64: bool,
    /// ELF machine number; 0 for packages that fit any processor.
    machine: u16,
}

fn arch_of(debian: &str) -> Option<Arch> {
    let (rpm, is_64, machine) = match debian {
        "amd64" => ("x86_64", true, 62),
        "arm64" => ("aarch64", true, 183),
        "i386" => ("i686", false, 3),
        "armhf" => ("armv7hl", false, 40),
        "ppc64el" => ("ppc64le", true, 21),
        "riscv64" => ("riscv64", true, 243),
        "all" => ("noarch", true, 0),
        _ => return None,
    };
    Some(Arch { rpm, is_64, machine })
}

/// Libraries the Debian control file names but programs may load only while running
/// (so they don't show up in the programs' own lists). Debian package → library file.
const DEBIAN_RUNTIME_LIBS: &[(&str, &str)] = &[
    ("libfontconfig1", "libfontconfig.so.1"),
    ("libfreetype6", "libfreetype.so.6"),
    ("libpixman-1-0", "libpixman-1.so.0"),
    ("libexpat1", "libexpat.so.1"),
    ("libxcb-imdkit1", "libxcb-imdkit.so.1"),
    ("libxfixes3", "libXfixes.so.3"),
    ("libxcb-render0", "libxcb-render.so.0"),
    ("libxau6", "libXau.so.6"),
    ("libxdmcp6", "libXdmcp.so.6"),
    ("libxcb-xkb1", "libxcb-xkb.so.1"),
    ("libxcursor1", "libXcursor.so.1"),
    ("libxrender1", "libXrender.so.1"),
    ("libcairo2", "libcairo.so.2"),
    ("libasound2", "libasound.so.2"),
    ("zlib1g", "libz.so.1"),
];

/// Debian packages whose Fedora name differs. JACK: Bitwig loads it only if it is there; on
/// Fedora, PipeWire's JACK layer is the provider that won't fight the rest of the sound system.
const DEBIAN_TO_FEDORA: &[(&str, &str)] = &[
    ("libjack-jackd2-0", "pipewire-jack-audio-connection-kit"),
    ("gnupg", "gnupg2"),
    ("python3-gi", "python3-gobject"),
    ("default-jre", "java"),
    ("default-jre-headless", "java-headless"),
];

/// Debian's own machinery: nothing to look for on Fedora.
const DEBIAN_MACHINERY: &[&str] =
    &["adduser", "apt", "debconf", "debianutils", "dpkg", "init-system-helpers", "lsb-base", "passwd", "sysvinit-utils", "ucf"];

/// Library names that exist on Debian but that Fedora calls something else or doesn't have.
/// Requiring one would make the package impossible to install.
const NOT_ON_FEDORA: &[&str] =
    &["libcurl-gnutls.so.4", "libbz2.so.1.0", "libpcap.so.0.8", "libjpeg.so.8", "libssl.so.1.0.0", "libcrypto.so.1.0.0"];

fn dep_name(debian: &str) -> &str {
    debian.split([' ', '(', '|', '[']).next().unwrap_or("").trim()
}

/// Debian's per-processor library folders, which Fedora doesn't search on its own.
const MULTIARCH_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/lib/i386-linux-gnu",
    "/usr/lib/arm-linux-gnueabihf",
    "/usr/lib/powerpc64le-linux-gnu",
    "/usr/lib/riscv64-linux-gnu",
];

fn parent(dest: &str) -> &str {
    dest.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

/// The program a script asks to be run with (`#!/usr/bin/env python3` → `python3`).
fn interpreter(path: &Path) -> Option<String> {
    let mut head = Vec::new();
    fs::File::open(path).ok()?.take(128).read_to_end(&mut head).ok()?;
    let line = std::str::from_utf8(head.strip_prefix(b"#!")?.split(|&c| c == b'\n').next()?).ok()?;
    let mut words = line.split_whitespace();
    let program = words.next()?;
    let name = match program.strip_prefix("/usr/bin/").or_else(|| program.strip_prefix("/bin/"))? {
        "env" => words.next()?,
        n => n,
    };
    valid_name(name).then(|| name.to_string())
}

#[derive(Default)]
struct Deps {
    requires: BTreeSet<String>,
    recommends: BTreeSet<String>,
    suggests: BTreeSet<String>,
    provides: BTreeSet<String>,
    /// Multiarch folders holding shared libraries.
    library_dirs: BTreeSet<&'static str>,
}

fn work_out_deps(info: &DebInfo, arch: &Arch, entries: &[Entry], progress: &dyn Progress, warnings: &mut Vec<String>) -> Deps {
    let mut deps = Deps::default();
    let suffix = if arch.is_64 { "()(64bit)" } else { "" };
    // Only real file names count as bundled: the loader looks libraries up by file name.
    // (Bitwig ships a Vulkan loader as `libvulkan.so`, but its programs ask for
    // `libvulkan.so.1`, so that one has to come from the system.)
    let bundled: BTreeSet<&str> = entries
        .iter()
        .filter(|e| !matches!(e.kind, Kind::Dir) && e.file_name().contains(".so"))
        .map(|e| e.file_name())
        .collect();
    let paths: HashSet<&str> = entries.iter().map(|e| e.dest.as_str()).collect();

    let mut needed: BTreeSet<String> = BTreeSet::new();
    let mut needed32: BTreeSet<String> = BTreeSet::new();
    let mut elf_count = 0;
    for e in entries {
        let dir = MULTIARCH_DIRS.iter().find(|d| **d == parent(&e.dest));
        if let Some(d) = dir
            && !matches!(e.kind, Kind::Dir)
            && e.file_name().contains(".so")
        {
            deps.library_dirs.insert(d);
        }
        if !matches!(e.kind, Kind::File) {
            continue;
        }
        if let Some(links) = read_elf_links(&e.src) {
            elf_count += 1;
            if links.machine == arch.machine && links.is_64 == arch.is_64 {
                if dir.is_some() || parent(&e.dest) == "/usr/lib" {
                    deps.provides.extend(links.soname.map(|s| format!("{s}{suffix}")));
                }
                needed.extend(links.needed);
                // Only the basic C and C++ libraries: their version names are the same everywhere,
                // so Fedora can say "too old" before installing.
                for (lib, version) in links.versions {
                    let known = ["GLIBC_2", "GLIBCXX_", "CXXABI_", "GCC_"].iter().any(|p| version.starts_with(p));
                    if known && !bundled.contains(lib.as_str()) {
                        let bits = if arch.is_64 { "(64bit)" } else { "" };
                        deps.requires.insert(format!("{lib}({version}){bits}"));
                    }
                }
            } else if arch.machine == 62 && links.machine == 3 {
                needed32.extend(links.needed); // 32-bit helper inside a 64-bit package
            }
            // Programs for other processors can't run here, so what they need doesn't matter.
        } else if e.mode & 0o111 != 0
            && let Some(name) = interpreter(&e.src)
        {
            let dest = format!("/usr/bin/{name}");
            if paths.contains(dest.as_str()) {
                continue;
            }
            if ["sh", "bash", "python3", "perl"].contains(&name.as_str()) {
                deps.requires.insert(dest);
            } else {
                deps.recommends.insert(dest);
            }
        }
    }
    progress.log(&format!("Programs and libraries examined: {elf_count}"));

    let mut missing = Vec::new();
    for lib in needed.iter().filter(|l| !bundled.contains(l.as_str())) {
        if lib.contains("musl") {
            continue; // for another kind of Linux
        }
        if NOT_ON_FEDORA.contains(&lib.as_str()) {
            missing.push(lib.clone());
            deps.recommends.insert(format!("{lib}{suffix}"));
        } else {
            deps.requires.insert(format!("{lib}{suffix}"));
        }
    }
    if !missing.is_empty() {
        warnings.push(format!(
            "Fedora has nothing called {}: the program may not open.",
            missing.join(", ")
        ));
    }
    for lib in needed32.iter().filter(|l| !bundled.contains(l.as_str())) {
        deps.suggests.insert(lib.clone()); // 32-bit extras are optional
    }

    let own_name = info.get("Package");
    let mut guessed = Vec::new();
    for dep in info.depends() {
        let name = match dep_name(&dep).split_once(':') {
            Some((n, "any" | "native")) => n,
            Some(_) => continue, // another processor: covered by the 32-bit scan above
            None => dep_name(&dep),
        };
        if let Some((_, lib)) = DEBIAN_RUNTIME_LIBS.iter().find(|(d, _)| *d == name) {
            // A shipped copy is enough: Bitwig's launcher puts its own library folder first.
            if !bundled.contains(lib) && arch.machine != 0 {
                deps.requires.insert(format!("{lib}{suffix}"));
            }
        } else if name == "xdg-utils" {
            deps.requires.insert(name.into());
        } else if let Some((_, pkg)) = DEBIAN_TO_FEDORA.iter().find(|(d, _)| *d == name) {
            deps.recommends.insert(pkg.to_string());
        } else if valid_name(name)
            && name != own_name
            && !DEBIAN_MACHINERY.contains(&name)
            && !["lib", "fonts-", "gir1.2-", "gcc-"].iter().any(|p| name.starts_with(p))
        {
            // Often called the same on Fedora. As a recommendation, it is ignored if not.
            deps.recommends.insert(name.to_string());
            guessed.push(name.to_string());
        }
        // Libraries (libc6, libx11-6...) are covered by the scan above.
    }
    if !guessed.is_empty() {
        warnings.push(format!(
            "The .deb also asks for {}. Fedora may call them something else: check that they got installed.",
            guessed.join(", ")
        ));
    }
    if !deps.library_dirs.is_empty() {
        warnings.push("The package adds libraries to the system, which may take the place of Fedora's own.".into());
    }
    deps.requires.retain(|r| !deps.provides.contains(r));
    deps
}

// ---------------------------------------------------------------- writing the .rpm

/// Folders that belong to this package and not to the system.
fn owns_dir(dest: &str, package: &str) -> bool {
    dest.starts_with("/opt/") || dest.split('/').any(|part| part == package)
}

/// Refuse pieces of Debian itself: on Fedora they would break the system.
fn refuse_system_parts(info: &DebInfo, entries: &[Entry]) -> Res<()> {
    let part = entries.iter().map(|e| e.dest.as_str()).find(|d| {
        d.starts_with("/boot/")
            || d.starts_with("/usr/lib/modules/")
            || (d.rsplit('/').next() == Some("libc.so.6") && (parent(d) == "/usr/lib" || parent(d) == "/usr/lib64" || MULTIARCH_DIRS.contains(&parent(d))))
    });
    if info.get("Essential") == "yes" || part.is_some() {
        return Err("This .deb is a piece of Debian/Ubuntu itself. It could break Fedora, so it isn't converted.".into());
    }
    Ok(())
}

/// Debian's own tools, which Fedora doesn't have or that work differently there.
const DEBIAN_TOOLS: &[&str] =
    &["dpkg", "deb-systemd", "update-rc.d", "invoke-rc.d", "apt-get", "apt-key", "apt-config", "ucf", "adduser"];

/// Turn one of the .deb's install scripts into an RPM one, or say why not.
///
/// dpkg tells a script what is happening with a word ("configure", "upgrade"...), RPM with the
/// number of copies installed; a line at the top translates.
fn scriptlet(kind: &str, package: &str, text: &str) -> Result<rpm::Scriptlet, String> {
    let (first, body) = text.split_once('\n').unwrap_or((text, ""));
    let command: Vec<&str> = first.strip_prefix("#!").unwrap_or("").split_whitespace().collect();
    if !matches!(command.first(), Some(&("/bin/sh" | "/bin/bash" | "/usr/bin/sh" | "/usr/bin/bash"))) {
        return Err("it isn't a shell script".into());
    }
    if body.contains("debconf/confmodule") {
        return Err("it asks questions with a Debian tool".into());
    }
    // If one of these two fails, the package can't be installed or taken off again.
    if matches!(kind, "preinst" | "prerm")
        && let Some(tool) = DEBIAN_TOOLS.iter().find(|t| body.contains(**t))
    {
        return Err(format!("it uses {tool}, which is Debian's"));
    }
    let translate = match kind {
        "preinst" => "if [ \"$1\" -gt 1 ]; then set -- upgrade; else set -- install; fi",
        "postinst" => "set -- configure",
        _ => "if [ \"$1\" = 0 ]; then set -- remove; else set -- upgrade; fi",
    };
    let script =
        format!("{translate}\nexport DPKG_MAINTSCRIPT_PACKAGE={package} DPKG_MAINTSCRIPT_NAME={kind}\n{body}");
    Ok(rpm::Scriptlet::new(script).prog(command))
}

/// `with_scripts` also carries over the .deb's install scripts, which run as administrator.
pub fn convert(deb: &Path, out_dir: &Path, with_scripts: bool, progress: &dyn Progress) -> Res<Outcome> {
    progress.stage("Reading the package's details…", 0.01);
    let info = read_info(deb)?;
    let name = info.get("Package").to_string();
    if !valid_name(&name) {
        return Err("The package name in the .deb isn't valid".into());
    }
    let (epoch, version, release) = split_version(info.get("Version"))?;
    let arch = arch_of(info.get("Architecture"))
        .ok_or_else(|| format!("The converter doesn't know this kind of processor: {}", info.get("Architecture")))?;
    progress.log(&format!("Package: {name} {version}-{release} ({})", arch.rpm));

    let staging = std::env::temp_dir().join(format!("deb2rpm-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir(&staging).map_err(err("temporary folder"))?;
    let result = (|| {
        let mut warnings = Vec::new();
        let entries = unpack_data(deb, &staging, progress, &mut warnings)?;
        progress.log(&format!("Items unpacked: {}", entries.len()));
        refuse_system_parts(&info, &entries)?;

        progress.stage("Finding the libraries it needs…", 0.32);
        let deps = work_out_deps(&info, &arch, &entries, progress, &mut warnings);
        if !info.scripts.is_empty() && !with_scripts {
            warnings.push(format!(
                "The .deb has its own install steps ({}), which weren't included; something may need setting up by hand.",
                info.scripts.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }

        progress.stage("Putting the RPM package together…", 0.40);
        let desc_full = info.get("Description");
        let (summary, description) = desc_full.split_once('\n').unwrap_or((desc_full, desc_full));
        let summary = if summary.trim().is_empty() { name.as_str() } else { summary.trim() };
        let description = if description.trim().is_empty() { summary } else { description.trim() };
        let config = rpm::BuildConfig::default().compression(rpm::CompressionWithLevel::Zstd(12));
        // A .deb doesn't state its licence in a form that can be read reliably.
        let mut b = rpm::PackageBuilder::new(&name, &version, "LicenseRef-See-Package", arch.rpm, summary);
        b.using_config(config)
            .release(release.as_str())
            .description(description)
            .vendor(info.get("Maintainer").split('<').next().unwrap_or("").trim())
            .packager("deb2rpm (converted from a .deb)");
        if let Some(e) = epoch {
            b.epoch(e);
        }
        if !info.get("Section").is_empty() {
            b.group(info.get("Section"));
        }
        if !info.get("Homepage").is_empty() {
            b.url(info.get("Homepage"));
        }
        for d in &deps.requires {
            b.requires(rpm::Dependency::any(d.as_str()));
        }
        for d in &deps.recommends {
            b.recommends(rpm::Dependency::any(d.as_str()));
        }
        for d in &deps.suggests {
            b.suggests(rpm::Dependency::any(d.as_str()));
        }
        for d in &deps.provides {
            b.provides(rpm::Dependency::any(d.as_str()));
        }
        // Keep the names the .deb declared so other packages can find it.
        for p in info.get("Provides").split(',').map(|s| dep_name(s.trim())).filter(|s| valid_name(s) && *s != name) {
            b.provides(rpm::Dependency::any(p));
        }

        if with_scripts {
            for (kind, text) in &info.scripts {
                match scriptlet(kind, &name, text) {
                    Ok(script) => {
                        match kind.as_str() {
                            "preinst" => b.pre_install_script(script),
                            "postinst" => b.post_install_script(script),
                            "prerm" => b.pre_uninstall_script(script),
                            _ => b.post_uninstall_script(script),
                        };
                        if let Some(tool) = DEBIAN_TOOLS.iter().find(|t| text.contains(**t)) {
                            warnings.push(format!("The {kind} step uses {tool}, which is Debian's: part of it may fail."));
                        }
                    }
                    Err(why) => warnings.push(format!("The {kind} install step was left out: {why}.")),
                }
            }
        }

        let parents: HashSet<&str> = entries.iter().map(|e| parent(&e.dest)).collect();
        let (mut files, mut dirs, mut links) = (0usize, 0usize, 0usize);
        for e in &entries {
            // Fedora convention: no group/world write permission on packaged files.
            let perms = (e.mode & 0o7755) as u16;
            match &e.kind {
                Kind::Dir => {
                    // Empty folders a program expects to find.
                    let empty = !parents.contains(e.dest.as_str())
                        && ["/var/lib/", "/var/cache/", "/var/log/", "/etc/"].iter().any(|p| e.dest.starts_with(p));
                    if empty || owns_dir(&e.dest, &name) {
                        b.with_dir_entry(rpm::FileOptions::dir(e.dest.as_str()).permissions(perms))
                            .map_err(err("folder"))?;
                        dirs += 1;
                    }
                }
                Kind::Link(target) => {
                    b.with_symlink(rpm::FileOptions::symlink(e.dest.as_str(), target.as_str()))
                        .map_err(err("link"))?;
                    links += 1;
                }
                Kind::File => {
                    let mut opts = rpm::FileOptions::new(e.dest.as_str()).permissions(perms);
                    let docs = ["/usr/share/doc/", "/usr/share/man/", "/usr/share/info/"];
                    if (e.dest.starts_with("/opt/") && e.file_name().starts_with("EULA"))
                        || e.dest == format!("/usr/share/doc/{name}/copyright")
                    {
                        opts = opts.license();
                    } else if docs.iter().any(|d| e.dest.starts_with(d)) {
                        opts = opts.doc();
                    }
                    if info.conffiles.contains(&e.dest) {
                        opts = opts.config().noreplace(); // updates keep the person's changes
                    }
                    b.with_file(&e.src, opts).map_err(err("file"))?;
                    files += 1;
                }
            }
        }
        if !deps.library_dirs.is_empty() {
            let text: String = deps.library_dirs.iter().map(|d| format!("{d}\n")).collect();
            let dest = format!("/etc/ld.so.conf.d/deb2rpm-{name}.conf");
            b.with_file_contents(text, rpm::FileOptions::new(dest).permissions(0o644)).map_err(err("file"))?;
            files += 1;
        }
        progress.log(&format!("{files} files, {dirs} folders, {links} links"));
        progress.stage("Compressing (this can take a few minutes)…", 0.45);
        let pkg = b.build().map_err(err("Couldn't create the RPM"))?;

        progress.stage("Saving the .rpm file…", 0.92);
        fs::create_dir_all(out_dir).map_err(err("output folder"))?;
        let rpm_path = pkg.write_to(out_dir).map_err(err("Couldn't save the RPM"))?;

        progress.stage("Checking that the RPM reads back correctly…", 0.96);
        let check = rpm::Package::open(&rpm_path).map_err(err("The saved RPM can't be read"))?;
        check.verify_digests().map_err(err("The RPM's checksums don't match"))?;
        progress.log("Checksums (SHA-256) confirmed");
        let size_bytes = fs::metadata(&rpm_path).map(|m| m.len()).unwrap_or(0);
        Ok(Outcome {
            rpm_path,
            file_count: files,
            dir_count: dirs,
            link_count: links,
            requires: deps.requires.into_iter().collect(),
            recommends: deps.recommends.into_iter().collect(),
            suggests: deps.suggests.into_iter().collect(),
            warnings,
            size_bytes,
        })
    })();
    let _ = fs::remove_dir_all(&staging);
    if result.is_ok() {
        progress.stage("Done!", 1.0);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let v = |s: &str| split_version(s).unwrap();
        assert_eq!(v("6.1"), (None, "6.1".into(), "1".into()));
        assert_eq!(v("2:1.4~rc1-3ubuntu1"), (Some(2), "1.4~rc1".into(), "3ubuntu1".into()));
        assert_eq!(v("1.0-beta-2"), (None, "1.0.beta".into(), "2".into()));
        assert!(split_version("1/../../x").is_err());
        assert!(split_version("").is_err());
    }

    #[test]
    fn nothing_escapes_the_staging_folder() {
        assert_eq!(safe_relative("./usr/bin/x").unwrap(), "usr/bin/x");
        assert_eq!(safe_relative("/etc/passwd").unwrap(), "etc/passwd");
        assert!(safe_relative("./a/../../b").is_err());
        assert!(!valid_name("../../home"));
        assert!(!valid_name(""));
    }

    #[test]
    fn fedora_paths() {
        assert_eq!(usr_merge("/lib/systemd/system/a.service"), "/usr/lib/systemd/system/a.service");
        assert_eq!(usr_merge("/bin/x"), "/usr/bin/x");
        assert_eq!(usr_merge("/library/x"), "/library/x");
        assert_eq!(absolute_link("/lib/a/b", "../../usr/share/c"), "/usr/share/c");
    }

    #[test]
    fn dependency_names() {
        assert_eq!(dep_name("libc6 (>= 2.34)"), "libc6");
        assert_eq!(dep_name("a | b"), "a");
    }

    #[test]
    fn control_text() {
        let f = parse_control("package: x\nPRE-DEPENDS: a\nDescription: one\n two\n .\n three\n");
        assert_eq!(f["Package"], "x");
        assert_eq!(f["Pre-Depends"], "a");
        assert_eq!(f["Description"], "one\ntwo\n\nthree");
    }

    #[test]
    fn install_scripts() {
        let s = scriptlet("postinst", "x", "#!/bin/sh -e\necho hi\n").unwrap();
        assert!(s.script.starts_with("set -- configure\n") && s.script.ends_with("echo hi\n"));
        assert!(scriptlet("postinst", "x", "#!/usr/bin/perl\n").is_err());
        assert!(scriptlet("prerm", "x", "#!/bin/sh\ndpkg -l\n").is_err());
    }

    /// A small .deb packed in each way Debian has used converts to the same .rpm contents.
    #[test]
    fn every_compression() {
        use std::io::Write;
        fn tarball(files: &[(&str, u32, &str)]) -> Vec<u8> {
            let mut t = tar::Builder::new(Vec::new());
            for (path, mode, text) in files {
                let mut h = tar::Header::new_gnu();
                h.set_size(text.len() as u64);
                h.set_mode(*mode);
                h.set_cksum();
                t.append_data(&mut h, path, text.as_bytes()).unwrap();
            }
            t.into_inner().unwrap()
        }
        struct Quiet;
        impl Progress for Quiet {
            fn stage(&self, _: &str, _: f32) {}
            fn log(&self, _: &str) {}
        }
        let dir = std::env::temp_dir().join(format!("deb2rpm-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let control = "Package: ola\nVersion: 1:2.0-3\nArchitecture: all\nMaintainer: A <a@b>\nDepends: python3\nDescription: Ola\n";
        let control = tarball(&[
            ("./control", 0o644, control),
            ("./conffiles", 0o644, "/etc/ola.conf\n"),
            ("./postinst", 0o755, "#!/bin/sh\necho ola\n"),
        ]);
        let data = tarball(&[
            ("./bin/ola", 0o755, "#!/usr/bin/python3\n"),
            ("./etc/ola.conf", 0o644, "a=1\n"),
            ("./usr/share/doc/ola/README", 0o644, "x\n"),
        ]);
        let gz = |d: &[u8]| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(d).unwrap();
            e.finish().unwrap()
        };
        let xz = |d: &[u8]| {
            let mut e = liblzma::write::XzEncoder::new(Vec::new(), 6);
            e.write_all(d).unwrap();
            e.finish().unwrap()
        };
        let bz = |d: &[u8]| {
            let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
            e.write_all(d).unwrap();
            e.finish().unwrap()
        };
        let packed: [(&str, Vec<u8>, Vec<u8>); 5] = [
            ("", control.clone(), data.clone()),
            (".gz", gz(&control), gz(&data)),
            (".xz", xz(&control), xz(&data)),
            (".bz2", bz(&control), bz(&data)),
            (".zst", zstd::encode_all(&control[..], 3).unwrap(), zstd::encode_all(&data[..], 3).unwrap()),
        ];
        for (kind, control, data) in packed {
            let deb = dir.join(format!("ola{kind}.deb"));
            let mut a = ar::Builder::new(fs::File::create(&deb).unwrap());
            let mut add = |name: String, d: &[u8]| {
                a.append(&ar::Header::new(name.into_bytes(), d.len() as u64), d).unwrap();
            };
            add("debian-binary".into(), b"2.0\n");
            add(format!("control.tar{kind}"), &control);
            add(format!("data.tar{kind}"), &data);
            drop(a);
            let out = convert(&deb, &dir, true, &Quiet).unwrap();
            let p = rpm::Package::open(&out.rpm_path).unwrap();
            let m = &p.metadata;
            assert_eq!((m.get_name().unwrap(), m.get_epoch().unwrap()), ("ola", 1), "{kind}");
            let files = m.get_file_entries().unwrap();
            let find = |x: &str| files.iter().find(|f| f.path() == Path::new(x)).unwrap();
            assert_eq!(find("/usr/bin/ola").mode().permissions() & 0o777, 0o755);
            assert!(find("/etc/ola.conf").flags().contains(rpm::FileFlags::CONFIG));
            assert!(find("/usr/share/doc/ola/README").flags().contains(rpm::FileFlags::DOC));
            assert!(m.get_post_install_script().unwrap().script.ends_with("echo ola\n"));
            assert_eq!(out.requires, ["/usr/bin/python3"]);
            fs::remove_file(&out.rpm_path).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
