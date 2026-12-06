//! Opaque, compact identities for source database inputs.

/// Stable identity of a file for the lifetime of a [`Vfs`](super::Vfs).
///
/// The numeric representation is intentionally private: callers must use the
/// VFS mapping instead of coupling semantic queries to URIs or paths.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FileId(u32);

impl FileId {
    pub(crate) const fn from_raw(raw: u32) -> FileId {
        FileId(raw)
    }

    /// Stable numeric value, intended for diagnostics and compact storage.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Stable identity of a group of files sharing resolution/configuration.
///
/// Source-root assignment is introduced independently from file interning so
/// project loading can migrate without changing `FileId` values.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SourceRootId(u32);

impl SourceRootId {
    pub const fn from_raw(raw: u32) -> SourceRootId {
        SourceRootId(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_value_types_with_stable_raw_values() {
        let file = FileId::from_raw(7);
        let root = SourceRootId::from_raw(3);
        assert_eq!(file.raw(), 7);
        assert_eq!(root.raw(), 3);
        assert_eq!(file, file);
    }
}
