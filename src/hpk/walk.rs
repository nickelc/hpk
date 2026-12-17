use std::ffi::OsStr;
use std::fs::File;
use std::io::prelude::*;
use std::io::Cursor;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;

use crate::read::FragmentedReader;
use crate::HpkError;
use crate::{copy, get_compression};
use crate::{DirEntry, Fragment, Header, HpkResult};

pub fn walk<P: AsRef<Path>>(file: P) -> HpkResult<HpkIter> {
    let file = file.as_ref().to_path_buf();
    let (mut f, _tempdir) = {
        let mut f = File::open(&file)?;

        if get_compression(&mut f)?.is_compressed() {
            let tempdir = tempfile::Builder::new().prefix("hpk").tempdir()?;
            let tmpfile = tempdir.path().join(
                file.file_name()
                    .and_then(OsStr::to_str)
                    .unwrap_or("temp.hpk"),
            );

            let fragment = Fragment::new(0, f.metadata()?.len());
            let mut r = FragmentedReader::new(&f, &[fragment]);
            let mut out = File::create(&tmpfile)?;
            copy(&mut r, &mut out)?;

            (File::open(tmpfile)?, Some(tempdir))
        } else {
            (f, None)
        }
    };

    let hdr = Header::read_from(&mut f)?;
    let file_size = f.metadata()?.len();
    let valid_extent =
        |offset: u64, length: u64| offset <= file_size && length <= file_size - offset;

    let entry_size = u64::from(hdr.fragments_per_file) * 8;
    if entry_size == 0
        || hdr.fragmented_filesystem_length < entry_size
        || hdr.fragmented_filesystem_length % entry_size != 0
        || !valid_extent(
            hdr.fragmented_filesystem_offset,
            hdr.fragmented_filesystem_length,
        )
    {
        return Err(HpkError::InvalidHeader);
    }

    let residual_length = hdr
        .fragments_residual_count
        .checked_mul(8)
        .ok_or(HpkError::InvalidHeader)?;
    if residual_length != 0 && !valid_extent(hdr.fragments_residual_offset, residual_length) {
        return Err(HpkError::InvalidHeader);
    }

    let mut fragments_data = Cursor::new(vec![0; hdr.fragmented_filesystem_length as usize]);

    f.seek(SeekFrom::Start(hdr.fragmented_filesystem_offset))?;
    f.read_exact(fragments_data.get_mut().as_mut_slice())?;

    let mut fragments = Vec::with_capacity(hdr.filesystem_entries());
    for _ in 0..hdr.filesystem_entries() {
        fragments.push(Fragment::read_nth_from(
            hdr.fragments_per_file as usize,
            &mut fragments_data,
        )?);
    }

    let mut residual_data = Cursor::new(vec![0; (hdr.fragments_residual_count * 8) as usize]);

    f.seek(SeekFrom::Start(hdr.fragments_residual_offset))?;
    f.read_exact(residual_data.get_mut().as_mut_slice())?;

    let residual_count = hdr.fragments_residual_count;
    let residuals = Fragment::read_nth_from(residual_count as usize, &mut residual_data)?;

    Ok(HpkIter {
        file,
        f,
        compressed: _tempdir.is_some(),
        header: hdr,
        start: Some(DirEntry::new_root()),
        fragments,
        residuals,
        stack_list: vec![],
    })
}

pub struct HpkIter {
    file: PathBuf,
    f: File,
    compressed: bool,
    header: Header,
    start: Option<DirEntry>,
    pub fragments: Vec<Vec<Fragment>>,
    pub residuals: Vec<Fragment>,
    stack_list: Vec<DirList>,
}

struct DirList {
    entries: Vec<DirEntry>,
}

impl Iterator for HpkIter {
    type Item = HpkResult<DirEntry>;

    fn next(&mut self) -> Option<HpkResult<DirEntry>> {
        if let Some(dent) = self.start.take() {
            return Some(self.handle_entry(dent));
        }
        while !self.stack_list.is_empty() {
            match self.stack_list.last_mut().expect("bug?").next() {
                None => self.pop(),
                Some(Err(err)) => return Some(Err(err)),
                Some(Ok(dent)) => {
                    return Some(self.handle_entry(dent));
                }
            }
        }
        None
    }
}

impl HpkIter {
    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn is_compressed(&self) -> bool {
        self.compressed
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn read_file<F>(&self, entry: &DirEntry, op: F) -> HpkResult<()>
    where
        F: FnOnce(FragmentedReader<&File>) -> HpkResult<()>,
    {
        if !entry.is_dir() {
            let fragments = &self.fragments[entry.index()];
            let r = FragmentedReader::new(&self.f, fragments);
            op(r)?;
        }
        Ok(())
    }

    fn handle_entry(&mut self, dent: DirEntry) -> HpkResult<DirEntry> {
        if dent.is_dir() {
            self.push(&dent)?;
        }
        Ok(dent)
    }

    fn push(&mut self, dent: &DirEntry) -> HpkResult<()> {
        let fragment = &self.fragments[dent.index()][0];
        let mut dir_entries = Cursor::new(vec![0; fragment.length as usize]);

        self.f.seek(SeekFrom::Start(fragment.offset))?;
        self.f.read_exact(dir_entries.get_mut().as_mut_slice())?;

        let mut list = vec![];
        while dir_entries.position() < fragment.length {
            let entry = DirEntry::read_from(dent.path(), dent.depth + 1, &mut dir_entries)?;
            list.push(entry);
        }
        self.stack_list.push(DirList { entries: list });
        Ok(())
    }

    fn pop(&mut self) {
        self.stack_list.pop().expect("cannot pop from empty stack");
    }
}

impl Iterator for DirList {
    type Item = HpkResult<DirEntry>;

    fn next(&mut self) -> Option<HpkResult<DirEntry>> {
        if self.entries.is_empty() {
            None
        } else {
            Some(Ok(self.entries.remove(0)))
        }
    }
}
