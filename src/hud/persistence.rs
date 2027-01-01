use super::state::{ClipboardItem, ItemKind, now_unix};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const COMPACTION_THRESHOLD: usize = 64;
thread_local! { static STORE: RefCell<Option<DiskStore>> = const { RefCell::new(None) }; }

pub fn init() {
    STORE.with(|s| *s.borrow_mut() = Some(DiskStore::open(data_path())));
}
pub fn active_indices() -> Vec<usize> {
    STORE.with(|s| {
        s.borrow()
            .as_ref()
            .map_or(Vec::new(), |st| st.active.clone())
    })
}
pub fn read_item(idx: usize) -> Option<ClipboardItem> {
    STORE.with(|s| s.borrow_mut().as_mut().and_then(|st| st.read_at(idx)))
}
pub fn id_at(idx: usize) -> Option<usize> {
    STORE.with(|s| s.borrow().as_ref().and_then(|st| st.id_at(idx)))
}
pub fn add_item(
    content: String,
    app_name: String,
    kind: ItemKind,
    image_data: Option<(&str, &[u8])>,
) {
    with_store(|st| st.add(content, app_name, kind, image_data));
}
pub fn remove_by_id(id: usize) {
    with_store(|st| st.remove(id as u32));
}
pub fn clear() {
    with_store(|st| st.clear());
}
pub fn enforce_limits(max_items: usize, max_age_secs: Option<u64>) {
    with_store(|st| st.enforce_limits(max_items, max_age_secs));
}
pub fn search(query: &str) -> Vec<usize> {
    STORE.with(|s| {
        s.borrow_mut()
            .as_mut()
            .map_or(Vec::new(), |st| st.search(query))
    })
}

pub fn load_blob_data(path: &str) -> Option<(String, Vec<u8>)> {
    let data = fs::read(path).ok()?;
    Some((
        ItemKind::blob_uti(path.rsplit('.').next().unwrap_or("bin")).into(),
        data,
    ))
}

fn data_path() -> PathBuf {
    super::settings::exe_dir().join("clipboard.jsonl")
}
fn with_store(f: impl FnOnce(&mut DiskStore)) {
    STORE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            f(st);
        }
    });
}

#[derive(Serialize, Deserialize)]
struct Entry {
    content: String,
    app_name: String,
    kind: String,
    captured_at: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    blob: Option<String>,
}
#[derive(Clone, Copy)]
struct Meta {
    id: u32,
    offset: u64,
    len: u32,
    captured_at: u64,
}
struct DiskStore {
    path: PathBuf,
    file: Option<File>,
    index: Vec<Meta>,
    deleted: HashSet<u32>,
    pub active: Vec<usize>,
    next_id: u32,
}

impl DiskStore {
    fn open(path: PathBuf) -> Self {
        let (index, next_id) = scan(&path);
        let mut s = Self {
            path: path.clone(),
            file: File::open(&path).ok(),
            index,
            deleted: HashSet::new(),
            active: Vec::new(),
            next_id,
        };
        s.rebuild_active();
        s
    }

    fn read_at(&mut self, idx: usize) -> Option<ClipboardItem> {
        let m = *self.meta_at(idx)?;
        let e: Entry = serde_json::from_slice(&self.line(&m)?).ok()?;
        Some(ClipboardItem {
            id: m.id as usize,
            content: e.content,
            app_name: e.app_name,
            captured_at: e.captured_at,
            kind: ItemKind::deserialize(&e.kind),
            blob_path: e.blob,
        })
    }

    fn id_at(&self, idx: usize) -> Option<usize> {
        Some(self.meta_at(idx)?.id as usize)
    }

    fn meta_at(&self, idx: usize) -> Option<&Meta> {
        self.index
            .get(idx)
            .filter(|m| !self.deleted.contains(&m.id))
    }

    fn add(
        &mut self,
        content: String,
        app_name: String,
        kind: ItemKind,
        image_data: Option<(&str, &[u8])>,
    ) {
        let deduped = self.dedup(&content);
        let (id, ts) = (self.next_id, now_unix());
        self.next_id += 1;
        let blob = image_data.map(|(tn, data)| {
            let ext = tn.rsplit('.').next().unwrap_or("bin");
            let dir = self.blobs_dir();
            let _ = fs::create_dir_all(&dir);
            let p = dir.join(format!("pb_{id}.{ext}"));
            let _ = fs::write(&p, data);
            p.to_string_lossy().into_owned()
        });
        let Ok(json) = serde_json::to_string(&Entry {
            content,
            app_name,
            kind: kind.serialize(),
            captured_at: ts,
            blob,
        }) else {
            return;
        };
        let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        else {
            return;
        };
        let offset = f.metadata().map_or(0, |m| m.len());
        if writeln!(f, "{json}").is_err() {
            return;
        }
        drop(f);
        self.index.push(Meta {
            id,
            offset,
            len: json.len() as u32,
            captured_at: ts,
        });
        if self.file.is_none() {
            self.file = File::open(&self.path).ok();
        }
        self.rebuild_active();
        if deduped {
            self.compact();
        }
    }

    fn remove(&mut self, id: u32) {
        if let Some(m) = self.index.iter().find(|m| m.id == id).copied() {
            if let Some(e) = self
                .line(&m)
                .and_then(|l| serde_json::from_slice::<Entry>(&l).ok())
            {
                if let Some(ref p) = e.blob {
                    let _ = fs::remove_file(p);
                }
            }
        }
        self.deleted.insert(id);
        self.rebuild_active();
        self.maybe_compact();
    }

    fn clear(&mut self) {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.path)
        else {
            return;
        };
        let _ = fs::remove_dir_all(self.blobs_dir());
        self.index.clear();
        self.deleted.clear();
        self.active.clear();
        self.file = Some(file);
    }

    fn blobs_dir(&self) -> PathBuf {
        self.path.with_file_name("blobs")
    }

    fn enforce_limits(&mut self, max_items: usize, max_age: Option<u64>) {
        let mut changed = false;
        if let Some(age) = max_age {
            let cutoff = now_unix().saturating_sub(age);
            for m in &self.index {
                if !self.deleted.contains(&m.id) && m.captured_at < cutoff {
                    self.deleted.insert(m.id);
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_active();
        }
        if self.active.len() > max_items {
            self.active[max_items..].iter().for_each(|&i| {
                self.deleted.insert(self.index[i].id);
            });
            changed = true;
        }
        if changed {
            self.rebuild_active();
            self.maybe_compact();
        }
    }

    fn search(&mut self, query: &str) -> Vec<usize> {
        let ql = query.to_lowercase();
        let qb = ql.as_bytes();
        let mut hits = Vec::new();
        for k in 0..self.active.len() {
            let i = self.active[k];
            let m = self.index[i];
            let Some(line) = self.line(&m) else {
                continue;
            };
            if !ci_contains(&line, qb) {
                continue;
            }
            if serde_json::from_slice::<Entry>(&line)
                .ok()
                .is_some_and(|e| e.content.to_lowercase().contains(&ql))
            {
                hits.push(i);
            }
        }
        hits
    }

    fn dedup(&mut self, content: &str) -> bool {
        let mut ids = Vec::new();
        for i in 0..self.index.len() {
            let m = self.index[i];
            if self.deleted.contains(&m.id) {
                continue;
            }
            if self
                .line(&m)
                .and_then(|l| serde_json::from_slice::<Entry>(&l).ok())
                .is_some_and(|e| e.content == content)
            {
                ids.push(m.id);
            }
        }
        let d = !ids.is_empty();
        ids.into_iter().for_each(|id| {
            self.deleted.insert(id);
        });
        d
    }

    fn rebuild_active(&mut self) {
        let mut a: Vec<usize> = self
            .index
            .iter()
            .enumerate()
            .filter(|(_, m)| !self.deleted.contains(&m.id))
            .map(|(i, _)| i)
            .collect();
        a.sort_by(|&x, &y| self.index[y].captured_at.cmp(&self.index[x].captured_at));
        self.active = a;
    }

    fn line(&mut self, m: &Meta) -> Option<Vec<u8>> {
        let file = self.file.as_mut()?;
        let mut buf = vec![0; m.len as usize];
        file.seek(SeekFrom::Start(m.offset)).ok()?;
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn maybe_compact(&mut self) {
        let d = self.deleted.len();
        if d > 0 && (d >= COMPACTION_THRESHOLD || d > self.index.len() / 2) {
            self.compact();
        }
    }

    fn compact(&mut self) {
        if self.file.is_none() {
            return;
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        let Ok(mut f) = File::create(&tmp) else {
            return;
        };
        for i in 0..self.index.len() {
            let m = self.index[i];
            let Some(line) = self.line(&m) else {
                continue;
            };
            if self.deleted.contains(&m.id) {
                if let Ok(e) = serde_json::from_slice::<Entry>(&line) {
                    if let Some(path) = e.blob {
                        let _ = fs::remove_file(path);
                    }
                }
                continue;
            }
            if f.write_all(&line).is_err() || f.write_all(b"\n").is_err() {
                let _ = fs::remove_file(&tmp);
                return;
            }
        }
        drop(f);
        self.file = None;
        if fs::rename(&tmp, &self.path).is_err() {
            self.file = File::open(&self.path).ok();
            let _ = fs::remove_file(&tmp);
            return;
        }
        let (index, next_id) = scan(&self.path);
        self.file = File::open(&self.path).ok();
        (self.index, self.next_id) = (index, next_id);
        self.deleted.clear();
        self.rebuild_active();
    }
}

fn scan(path: &PathBuf) -> (Vec<Meta>, u32) {
    let Ok(file) = File::open(path) else {
        return (Vec::new(), 0);
    };
    let mut reader = BufReader::new(file);
    let mut entries = Vec::new();
    let mut buf = Vec::new();
    let mut offset = 0u64;
    let mut nid = 0u32;
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if !line.is_empty() && line.contains(&b'{') {
            entries.push(Meta {
                id: nid,
                offset,
                len: line.len() as u32,
                captured_at: extract_ts(line),
            });
            nid += 1;
        }
        offset += n as u64;
    }
    (entries, nid)
}

fn extract_ts(line: &[u8]) -> u64 {
    const K: &[u8] = b"\"captured_at\":";
    line.windows(K.len())
        .position(|w| w == K)
        .and_then(|i| {
            let r = &line[i + K.len()..];
            let s = r.iter().position(|&b| b.is_ascii_digit())?;
            let e = s + r[s..].iter().take_while(|&&b| b.is_ascii_digit()).count();
            std::str::from_utf8(&r[s..e]).ok()?.parse().ok()
        })
        .unwrap_or(0)
}

fn ci_contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || (haystack.len() >= needle.len()
            && haystack.windows(needle.len()).any(|w| {
                w.iter()
                    .zip(needle)
                    .all(|(&a, &b)| a.to_ascii_lowercase() == b)
            }))
}
