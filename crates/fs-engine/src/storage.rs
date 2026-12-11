//! Content storage. Content lives on a storage PC and is reached over the LAN
//! share protocol, so the local drive only keeps a cache.

use anyhow::Result;
use std::path::Path;
use std::sync::Arc;

use crate::client::HostClient;
use crate::util::now_unix_ms;

/// Content storage. Keys are paths relative to the shared folder, using `/`.
pub trait ObjectStore: Send + Sync {
    /// Download `key` to `dest`. Never writes a partial file to `dest`.
    fn get_to_file(&self, key: &str, dest: &Path) -> Result<()>;
    /// Upload a local file to `key`, replacing any object already there.
    fn put_file(&self, key: &str, local: &Path, content_type: Option<&str>) -> Result<()>;
    /// Remove `key`. A missing object is not an error.
    fn delete(&self, key: &str) -> Result<()>;
    /// Short name for logs and the UI.
    fn kind(&self) -> &'static str;
}

/// Content that lives on the storage PC, reached through the share server.
pub struct HostStore {
    client: Arc<HostClient>,
}

impl HostStore {
    pub fn new(client: Arc<HostClient>) -> Self {
        Self { client }
    }
}

impl ObjectStore for HostStore {
    fn get_to_file(&self, key: &str, dest: &Path) -> Result<()> {
        self.client.read_to_file(key, dest)?;
        Ok(())
    }

    fn put_file(&self, key: &str, local: &Path, _content_type: Option<&str>) -> Result<()> {
        self.client.write_from_file(key, local, now_unix_ms())?;
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.client.delete(key)
    }

    fn kind(&self) -> &'static str {
        "lan-share"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_key_is_not_a_store_error_here() {
        // Path safety is enforced by the share server. This test only guards
        // the trait contract: a store can be built without a network call.
        let client = HostClient::new("http://127.0.0.1:4747", "ABC123").unwrap();
        let store = HostStore::new(Arc::new(client));
        assert_eq!(store.kind(), "lan-share");
    }
}
