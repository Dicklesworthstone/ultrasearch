//! Bounded retry of tantivy's atomic metadata replacement.
//!
//! A commit ends by atomically replacing `meta.json` (and `.managed.json`):
//! write a temporary file beside it, then rename it over the target. On
//! Windows the rename fails with `ERROR_ACCESS_DENIED` while another process
//! holds the previous file open without delete sharing, which real-time
//! antivirus scanning of the file written by the previous commit does for a
//! few milliseconds. tantivy does not retry, so the whole batch commit failed.
//!
//! This wrapper retries only that operation, only for `PermissionDenied`, a
//! bounded number of times. Every other operation and error is passed through
//! unchanged. The commit is not prepared again: the retry happens inside the
//! single `commit()` call, at the step that failed.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, FileSlice, Lock, WatchCallback, WatchHandle, WritePtr,
};

/// Attempts for one atomic write, including the first.
const ATOMIC_WRITE_ATTEMPTS: u32 = 8;
/// Delay before the second attempt; it doubles up to [`MAX_RETRY_DELAY`].
/// Eight attempts sleep 10+20+40+80+160+320+320 = 950 ms in total at most.
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(10);
const MAX_RETRY_DELAY: Duration = Duration::from_millis(320);

/// A [`Directory`] that retries transient `PermissionDenied` failures of
/// [`Directory::atomic_write`] and delegates everything else to `inner`.
#[derive(Clone, Debug)]
pub struct RetryingDirectory<D> {
    inner: D,
}

impl<D> RetryingDirectory<D> {
    pub fn new(inner: D) -> Self {
        Self { inner }
    }
}

impl<D: Directory + Clone> Directory for RetryingDirectory<D> {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }

    fn open_read(&self, path: &Path) -> Result<FileSlice, OpenReadError> {
        self.inner.open_read(path)
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.inner.open_write(path)
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        let mut delay = FIRST_RETRY_DELAY;
        let mut attempt = 1;
        loop {
            match self.inner.atomic_write(path, data) {
                Err(error)
                    if error.kind() == io::ErrorKind::PermissionDenied
                        && attempt < ATOMIC_WRITE_ATTEMPTS =>
                {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(MAX_RETRY_DELAY);
                    attempt += 1;
                }
                outcome => return outcome,
            }
        }
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.inner.sync_directory()
    }

    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }

    fn watch(&self, watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(watch_callback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tantivy::directory::RamDirectory;
    use tantivy::schema::{STORED, Schema, TEXT};
    use tantivy::{Index, IndexSettings, IndexWriter, TantivyDocument, doc};

    /// Lets the first `meta.json` write (index creation) through, then fails
    /// the next `failures` writes of it (the commit's replacement) with `kind`.
    #[derive(Clone, Debug)]
    struct FlakyMeta {
        inner: RamDirectory,
        failures: u32,
        kind: io::ErrorKind,
        meta_writes: Arc<AtomicU32>,
    }

    impl FlakyMeta {
        fn new(failures: u32, kind: io::ErrorKind) -> Self {
            Self {
                inner: RamDirectory::create(),
                failures,
                kind,
                meta_writes: Arc::new(AtomicU32::new(0)),
            }
        }
    }

    impl Directory for FlakyMeta {
        fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
            self.inner.get_file_handle(path)
        }
        fn delete(&self, path: &Path) -> Result<(), DeleteError> {
            self.inner.delete(path)
        }
        fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
            self.inner.exists(path)
        }
        fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
            self.inner.open_write(path)
        }
        fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
            self.inner.atomic_read(path)
        }
        fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
            if path == Path::new("meta.json") {
                let seen = self.meta_writes.fetch_add(1, Ordering::SeqCst);
                if seen >= 1 && seen - 1 < self.failures {
                    return Err(io::Error::new(self.kind, "injected meta.json failure"));
                }
            }
            self.inner.atomic_write(path, data)
        }
        fn sync_directory(&self) -> io::Result<()> {
            self.inner.sync_directory()
        }
        fn watch(&self, watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
            self.inner.watch(watch_callback)
        }
    }

    /// Create an index (the first `meta.json` write), then commit one
    /// document through a single `commit()` (the replacement under test).
    fn commit_one_document(directory: FlakyMeta, retry: bool) -> tantivy::Result<u64> {
        let mut schema = Schema::builder();
        let body = schema.add_text_field("body", TEXT | STORED);
        let schema = schema.build();
        let index = if retry {
            Index::create(
                RetryingDirectory::new(directory),
                schema,
                IndexSettings::default(),
            )?
        } else {
            Index::create(directory, schema, IndexSettings::default())?
        };
        let mut writer: IndexWriter<TantivyDocument> =
            index.writer_with_num_threads(1, 15_000_000)?;
        writer.add_document(doc!(body => "replaced after a sharing violation"))?;
        writer.commit()?;
        let reader = index.reader()?;
        reader.reload()?;
        Ok(reader.searcher().num_docs())
    }

    #[test]
    fn transient_permission_denied_on_meta_replace_does_not_fail_the_commit() {
        let directory = FlakyMeta::new(3, io::ErrorKind::PermissionDenied);
        let writes = Arc::clone(&directory.meta_writes);
        assert_eq!(commit_one_document(directory, true).expect("commit"), 1);
        // Creation, three refused replacements, then the one that landed.
        assert_eq!(writes.load(Ordering::SeqCst), 5);

        // Without the wrapper the same sharing violation fails the commit.
        let directory = FlakyMeta::new(3, io::ErrorKind::PermissionDenied);
        let error = commit_one_document(directory, false).expect_err("unwrapped commit");
        assert!(
            error.to_string().contains("injected meta.json failure"),
            "{error}"
        );
    }

    #[test]
    fn persistent_or_other_failures_are_not_hidden() {
        let directory = FlakyMeta::new(u32::MAX, io::ErrorKind::PermissionDenied);
        let writes = Arc::clone(&directory.meta_writes);
        assert!(commit_one_document(directory, true).is_err());
        assert_eq!(
            writes.load(Ordering::SeqCst),
            1 + ATOMIC_WRITE_ATTEMPTS,
            "a lasting PermissionDenied gives up after the bounded attempts"
        );

        let directory = FlakyMeta::new(1, io::ErrorKind::NotFound);
        let writes = Arc::clone(&directory.meta_writes);
        assert!(commit_one_document(directory, true).is_err());
        assert_eq!(
            writes.load(Ordering::SeqCst),
            2,
            "other errors are returned at once"
        );
    }
}
