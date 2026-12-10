//! A disk-backed `ObjectStorage` stand-in, using the same seam as the store's replication tests.
//! Separate processes share objects; counters record logical object writes, not HTTP/multipart requests.
use chunk_store::{Listed, ObjectStorage};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub struct Local(pub PathBuf);

impl Local {
    fn record(&self) -> io::Result<()> {
        fs::OpenOptions::new().create(true).append(true).open(self.0.join("puts"))?.write_all(b"p")
    }
}

impl ObjectStorage for Local {
    fn put(&self, key: &str, bytes: Vec<u8>) -> io::Result<()> {
        self.put_parts(key, &mut std::iter::once(Ok(bytes)))
    }

    fn put_parts(&self, key: &str, parts: &mut dyn Iterator<Item = io::Result<Vec<u8>>>) -> io::Result<()> {
        let path = self.0.join(key);
        fs::create_dir_all(path.parent().ok_or_else(|| io::Error::other("object parent"))?)?;
        let temporary = path.with_extension("upload");
        let mut file = fs::File::create(&temporary)?;
        for part in parts {
            file.write_all(&part?)?;
        }
        file.sync_all()?;
        fs::rename(temporary, path)?;
        self.record()
    }

    fn create(&self, key: &str, bytes: Vec<u8>) -> io::Result<bool> {
        let path = self.0.join(key);
        fs::create_dir_all(path.parent().ok_or_else(|| io::Error::other("object parent"))?)?;
        match fs::OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut file) => {
                file.write_all(&bytes)?;
                file.sync_all()?;
                self.record()?;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn get(&self, key: &str) -> io::Result<Vec<u8>> {
        fs::read(self.0.join(key))
    }

    fn get_into(&self, key: &str, writer: &mut dyn io::Write) -> io::Result<()> {
        io::copy(&mut fs::File::open(self.0.join(key))?, writer).map(drop)
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        fn walk(root: &Path, directory: &Path, objects: &mut Vec<Listed>) -> io::Result<()> {
            let entries = match fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let metadata = entry.metadata()?;
                if metadata.is_dir() {
                    walk(root, &path, objects)?;
                } else if path.extension().is_none_or(|extension| extension != "upload") {
                    objects.push(Listed {
                        key: path.strip_prefix(root).map_err(io::Error::other)?.to_string_lossy().into(),
                        size: metadata.len(),
                        modified: metadata.modified()?,
                    });
                }
            }
            Ok(())
        }
        let mut objects = Vec::new();
        walk(&self.0, &self.0.join(prefix), &mut objects)?;
        Ok(objects)
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        match fs::remove_file(self.0.join(key)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_stream_round_trip_and_claims_are_create_only() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Local(directory.path().into());
        storage.put_parts("epochs/1/snapshot.db", &mut [Ok(vec![1; 8192]), Ok(vec![2; 8192])].into_iter()).unwrap();
        assert!(storage.create("epochs/1/claim", b"owner".to_vec()).unwrap());
        assert!(!storage.create("epochs/1/claim", b"other".to_vec()).unwrap());
        assert_eq!(storage.get("epochs/1/claim").unwrap(), b"owner");
        let mut restored = Vec::new();
        storage.get_into("epochs/1/snapshot.db", &mut restored).unwrap();
        assert_eq!(restored, [vec![1; 8192], vec![2; 8192]].concat());
        assert_eq!(storage.list("epochs/1").unwrap().len(), 2);
        assert_eq!(fs::metadata(directory.path().join("puts")).unwrap().len(), 2);
        storage.delete("epochs/1/snapshot.db").unwrap();
        storage.delete("epochs/1/snapshot.db").unwrap();
        assert_eq!(storage.list("epochs/1").unwrap().len(), 1);
        assert!(storage.list("epochs/2").unwrap().is_empty());
    }
}
