//! Inode management for the FUSE filesystem.
//!
//! This module provides inode allocation and mapping between:
//! - Real file paths and their inodes
//! - Virtual DDS files and their inodes
//!
//! Virtual inodes use a high base value to distinguish them from real file inodes.
//!
//! # Thread Safety
//!
//! This module uses lock-free data structures (`DashMap` and `AtomicU64`) to
//! ensure safe concurrent access from async contexts without blocking Tokio
//! worker threads.

use crate::fuse::{DdsFilename, TextureKind};
use dashmap::DashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Base inode for generated DDS files (virtual files).
///
/// Virtual inodes start at this value to avoid collision with real file inodes.
pub const VIRTUAL_INODE_BASE: u64 = 0x1000_0000_0000_0000;

/// Added to a lit texture's virtual inode so it never shares one with the
/// ortho texture of the same row, column and zoom (R8). Above every bit
/// `row << 32` can reach for real zoom levels, below `VIRTUAL_INODE_BASE`.
pub const LIT_INODE_FLAG: u64 = 1 << 59;

/// Manages inode allocation and path/coordinate mappings.
///
/// This struct is thread-safe and can be shared across FUSE handler threads.
/// Uses lock-free data structures (`DashMap` and `AtomicU64`) to avoid blocking
/// Tokio worker threads during FUSE operations.
///
/// # Responsibilities
///
/// - Allocate unique inodes for real files
/// - Map paths to inodes and vice versa
/// - Create deterministic virtual inodes for DDS coordinates
/// - Track virtual inode to DDS coordinate mappings
///
/// # Example
///
/// ```ignore
/// use xearthlayer::fuse::support::inode::InodeManager;
/// use std::path::PathBuf;
///
/// let manager = InodeManager::new(PathBuf::from("/scenery"));
///
/// // Get inode for a real file
/// let inode = manager.get_or_create_inode(&PathBuf::from("/scenery/tile.dsf"));
///
/// // Create virtual inode for DDS
/// let coords = DdsFilename { row: 100, col: 200, zoom: 16, map_type: "BI".to_string(), kind: TextureKind::Ortho };
/// let virtual_inode = manager.create_virtual_inode(coords);
/// ```
pub struct InodeManager {
    /// Inode to path mapping for real files (lock-free)
    inode_to_path: DashMap<u64, PathBuf>,
    /// Path to inode mapping for real files (lock-free)
    path_to_inode: DashMap<PathBuf, u64>,
    /// Virtual inode to DDS filename mapping (lock-free)
    virtual_inode_to_dds: DashMap<u64, DdsFilename>,
    /// Next available inode for real files (atomic)
    next_inode: AtomicU64,
}

impl InodeManager {
    /// Create a new inode manager with the given root directory.
    ///
    /// The root directory is assigned inode 1 (the FUSE root inode).
    pub fn new(root_dir: PathBuf) -> Self {
        let inode_to_path = DashMap::new();
        let path_to_inode = DashMap::new();

        // Reserve inode 1 for root
        inode_to_path.insert(1, root_dir.clone());
        path_to_inode.insert(root_dir, 1);

        Self {
            inode_to_path,
            path_to_inode,
            virtual_inode_to_dds: DashMap::new(),
            next_inode: AtomicU64::new(2),
        }
    }

    /// Get or create an inode for a real file path.
    ///
    /// If the path already has an inode, returns it.
    /// Otherwise, allocates a new inode and stores the mapping.
    ///
    /// This operation is lock-free and safe to call from async contexts.
    pub fn get_or_create_inode(&self, path: &Path) -> u64 {
        // Fast path: check if inode already exists
        if let Some(inode) = self.path_to_inode.get(path) {
            return *inode;
        }

        // Slow path: allocate new inode atomically
        // Use fetch_add for atomic increment - this is lock-free
        let inode = self.next_inode.fetch_add(1, Ordering::Relaxed);

        // Insert into both maps
        // DashMap handles concurrent inserts safely
        self.path_to_inode.insert(path.to_path_buf(), inode);
        self.inode_to_path.insert(inode, path.to_path_buf());

        inode
    }

    /// Get the path for a real file inode.
    ///
    /// Returns `None` if the inode is not mapped to a path.
    /// This operation is lock-free.
    pub fn get_path(&self, inode: u64) -> Option<PathBuf> {
        self.inode_to_path.get(&inode).map(|r| r.value().clone())
    }

    /// Run `f` on the path of a real file inode without cloning it.
    ///
    /// For callers on the hot path that only need to look at the path. `f`
    /// runs while the map shard is read-locked: keep it short and never call
    /// back into the manager from it.
    pub fn with_path<R>(&self, inode: u64, f: impl FnOnce(&Path) -> R) -> Option<R> {
        self.inode_to_path.get(&inode).map(|r| f(r.value()))
    }

    /// Get the inode for a path if it exists.
    ///
    /// Unlike `get_or_create_inode`, this does not allocate a new inode.
    /// This operation is lock-free.
    pub fn get_inode(&self, path: &Path) -> Option<u64> {
        self.path_to_inode.get(path).map(|r| *r.value())
    }

    /// Create a virtual inode for a DDS file.
    ///
    /// The inode is deterministically computed from the coordinates,
    /// ensuring the same coordinates always produce the same inode.
    /// This operation is lock-free.
    pub fn create_virtual_inode(&self, coords: DdsFilename) -> u64 {
        let inode = Self::compute_virtual_inode(&coords);
        self.virtual_inode_to_dds.insert(inode, coords);
        inode
    }

    /// Compute the virtual inode for given coordinates.
    ///
    /// This is a pure function that deterministically maps coordinates to inodes.
    fn compute_virtual_inode(coords: &DdsFilename) -> u64 {
        let kind_flag = match coords.kind {
            TextureKind::Ortho => 0,
            TextureKind::Lit => LIT_INODE_FLAG,
        };
        VIRTUAL_INODE_BASE
            + kind_flag
            + ((coords.row as u64) << 32)
            + ((coords.col as u64) << 8)
            + (coords.zoom as u64)
    }

    /// Check if an inode is virtual (generated DDS).
    pub fn is_virtual_inode(inode: u64) -> bool {
        inode >= VIRTUAL_INODE_BASE
    }

    /// Get DDS coordinates for a virtual inode.
    ///
    /// Returns `None` if the inode is not a registered virtual inode.
    /// This operation is lock-free.
    pub fn get_virtual_dds(&self, inode: u64) -> Option<DdsFilename> {
        self.virtual_inode_to_dds
            .get(&inode)
            .map(|r| r.value().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn with_path_lends_the_stored_path_and_misses_unknown_inodes() {
        let manager = InodeManager::new(PathBuf::from("/"));
        let ino = manager.get_or_create_inode(Path::new("textures/a.dds"));
        assert_eq!(
            manager.with_path(ino, |p| p.to_path_buf()),
            Some(PathBuf::from("textures/a.dds"))
        );
        assert_eq!(manager.with_path(999, |_| ()), None);
    }

    #[test]
    fn test_lit_and_ortho_inodes_differ_for_the_same_coords() {
        let manager = InodeManager::new(PathBuf::from("/"));
        let ortho = DdsFilename {
            row: 25712,
            col: 12960,
            zoom: 16,
            map_type: "BI".into(),
            kind: TextureKind::Ortho,
        };
        let lit = DdsFilename {
            kind: TextureKind::Lit,
            ..ortho.clone()
        };
        let (a, b) = (
            manager.create_virtual_inode(ortho.clone()),
            manager.create_virtual_inode(lit.clone()),
        );
        assert_ne!(a, b);
        assert_eq!(b, a + LIT_INODE_FLAG);
        assert!(InodeManager::is_virtual_inode(b));
        assert_eq!(manager.get_virtual_dds(a), Some(ortho));
        assert_eq!(manager.get_virtual_dds(b), Some(lit));
    }

    #[test]
    fn test_new_reserves_root_inode() {
        let root = PathBuf::from("/test/scenery");
        let manager = InodeManager::new(root.clone());

        assert_eq!(manager.get_path(1), Some(root.clone()));
        assert_eq!(manager.get_inode(&root), Some(1));
    }

    #[test]
    fn test_get_or_create_inode_creates_new() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let path = temp.path().join("test.dsf");
        let inode = manager.get_or_create_inode(&path);

        assert!(inode >= 2); // Inode 1 is root
        assert_eq!(manager.get_path(inode), Some(path.clone()));
        assert_eq!(manager.get_inode(&path), Some(inode));
    }

    #[test]
    fn test_get_or_create_inode_returns_existing() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let path = temp.path().join("test.dsf");
        let inode1 = manager.get_or_create_inode(&path);
        let inode2 = manager.get_or_create_inode(&path);

        assert_eq!(inode1, inode2);
    }

    #[test]
    fn test_get_or_create_inode_unique_per_path() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let path1 = temp.path().join("test1.dsf");
        let path2 = temp.path().join("test2.dsf");

        let inode1 = manager.get_or_create_inode(&path1);
        let inode2 = manager.get_or_create_inode(&path2);

        assert_ne!(inode1, inode2);
    }

    #[test]
    fn test_get_path_returns_none_for_unknown() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        assert_eq!(manager.get_path(999), None);
    }

    #[test]
    fn test_get_inode_returns_none_for_unknown() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let unknown_path = temp.path().join("unknown.dsf");
        assert_eq!(manager.get_inode(&unknown_path), None);
    }

    #[test]
    fn test_is_virtual_inode() {
        assert!(!InodeManager::is_virtual_inode(1));
        assert!(!InodeManager::is_virtual_inode(1000));
        assert!(!InodeManager::is_virtual_inode(VIRTUAL_INODE_BASE - 1));
        assert!(InodeManager::is_virtual_inode(VIRTUAL_INODE_BASE));
        assert!(InodeManager::is_virtual_inode(VIRTUAL_INODE_BASE + 1));
        assert!(InodeManager::is_virtual_inode(u64::MAX));
    }

    #[test]
    fn test_create_virtual_inode() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let coords = DdsFilename {
            row: 100,
            col: 200,
            zoom: 16,
            map_type: "BI".to_string(),
            kind: TextureKind::Ortho,
        };

        let inode = manager.create_virtual_inode(coords.clone());

        assert!(InodeManager::is_virtual_inode(inode));
        assert_eq!(manager.get_virtual_dds(inode), Some(coords));
    }

    #[test]
    fn test_create_virtual_inode_deterministic() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let coords1 = DdsFilename {
            row: 100,
            col: 200,
            zoom: 16,
            map_type: "BI".to_string(),
            kind: TextureKind::Ortho,
        };
        let coords2 = DdsFilename {
            row: 100,
            col: 200,
            zoom: 16,
            map_type: "BI".to_string(),
            kind: TextureKind::Ortho,
        };

        let inode1 = manager.create_virtual_inode(coords1);
        let inode2 = manager.create_virtual_inode(coords2);

        assert_eq!(inode1, inode2);
    }

    #[test]
    fn test_create_virtual_inode_unique_for_different_coords() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        let coords1 = DdsFilename {
            row: 100,
            col: 200,
            zoom: 16,
            map_type: "BI".to_string(),
            kind: TextureKind::Ortho,
        };
        let coords2 = DdsFilename {
            row: 100,
            col: 201,
            zoom: 16,
            map_type: "BI".to_string(),
            kind: TextureKind::Ortho,
        };

        let inode1 = manager.create_virtual_inode(coords1);
        let inode2 = manager.create_virtual_inode(coords2);

        assert_ne!(inode1, inode2);
    }

    #[test]
    fn test_get_virtual_dds_returns_none_for_unknown() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        assert_eq!(manager.get_virtual_dds(VIRTUAL_INODE_BASE + 999), None);
    }

    #[test]
    fn test_virtual_and_real_inodes_dont_collide() {
        let temp = tempdir().unwrap();
        let manager = InodeManager::new(temp.path().to_path_buf());

        // Create many real inodes
        for i in 0..1000 {
            let path = temp.path().join(format!("file{}.dsf", i));
            let inode = manager.get_or_create_inode(&path);
            assert!(!InodeManager::is_virtual_inode(inode));
        }

        // Create virtual inode
        let coords = DdsFilename {
            row: 100,
            col: 200,
            zoom: 16,
            map_type: "BI".to_string(),
            kind: TextureKind::Ortho,
        };
        let virtual_inode = manager.create_virtual_inode(coords);
        assert!(InodeManager::is_virtual_inode(virtual_inode));
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn test_concurrent_inode_allocation() {
        use std::sync::Arc;
        use std::thread;

        let temp = tempdir().unwrap();
        let manager = Arc::new(InodeManager::new(temp.path().to_path_buf()));
        let mut handles = Vec::new();

        // Spawn 10 threads, each creating 100 inodes
        for t in 0..10 {
            let manager = Arc::clone(&manager);
            let base_path = temp.path().to_path_buf();
            handles.push(thread::spawn(move || {
                let mut inodes = Vec::new();
                for i in 0..100 {
                    let path = base_path.join(format!("thread{}_file{}.dsf", t, i));
                    let inode = manager.get_or_create_inode(&path);
                    inodes.push((path, inode));
                }
                inodes
            }));
        }

        // Collect all results
        let mut all_inodes = Vec::new();
        for handle in handles {
            all_inodes.extend(handle.join().unwrap());
        }

        // Verify: all inodes should be unique (no duplicates from race conditions)
        let mut seen_inodes = std::collections::HashSet::new();
        for (path, inode) in &all_inodes {
            assert!(
                seen_inodes.insert(*inode),
                "Duplicate inode {} for path {:?}",
                inode,
                path
            );
            // Verify mapping is correct
            assert_eq!(manager.get_path(*inode), Some(path.clone()));
            assert_eq!(manager.get_inode(path), Some(*inode));
        }

        // Should have 1000 unique inodes (10 threads × 100 files)
        assert_eq!(seen_inodes.len(), 1000);
    }
}
