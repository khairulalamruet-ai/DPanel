//! Reading the backup of another hosting panel into one common model (T15.01 - T15.03).
//!
//! ```text
//! backup archive --Archive::scan--> table of contents + small files
//!                --ImportSource--> ImportModel (account, domains, databases, mail, DNS, ...)
//! ```
//!
//! The model names what the account has; the files and dumps stay in the archive and are
//! streamed out by the executor. Reading never writes to disk, and every path a source puts
//! in the model is an [`ArchivePath`] that cannot leave the archive.

mod archive;
pub mod cpanel;
pub mod cwp;
pub mod cyberpanel;
pub mod directadmin;
mod extract;
pub mod interworx;
pub mod ispconfig;
mod model;
mod plan;
pub mod plesk;
pub mod vestacp;
pub mod webuzo;
mod zone;

pub use archive::{Archive, HOME, Limits};
pub use extract::{Repacked, copy_file, repack};
pub use model::*;
pub use plan::{
    Action, Conflict, Existing, Include, OnConflict, Options, Plan, Resolution, Skipped, Step, plan,
};
pub use zone::parse_zone;

use std::io::Read;

/// Why a backup could not be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ImportError {
    /// The archive is not a readable tar (or gzip) file.
    #[error("the archive cannot be read: {0}")]
    Archive(String),
    /// A path in the archive would leave it.
    #[error("unsafe path in the archive: {0}")]
    UnsafePath(String),
    /// The archive passes a limit.
    #[error("the archive is too big: {0}")]
    TooBig(String),
    /// No source recognises the archive.
    #[error("this is not a backup of a supported panel")]
    Unrecognised,
    /// The archive is of a known panel but its content is not usable.
    #[error("invalid backup: {0}")]
    Invalid(String),
}

/// A panel whose backups can be read.
pub trait ImportSource {
    /// The panel.
    fn kind(&self) -> SourceKind;
    /// Whether the archive looks like this panel's.
    fn detect(&self, archive: &Archive) -> bool;
    /// Which paths under the home directory the reader wants listed or read.
    fn keep_home(&self, path: &str) -> bool;
    /// Reads the model.
    ///
    /// # Errors
    /// [`ImportError`].
    fn parse(&self, archive: &Archive) -> Result<ImportModel, ImportError>;
}

/// cPanel.
pub struct Cpanel;
/// CyberPanel.
pub struct Cyberpanel;
/// Webuzo (the export the panel makes on a Webuzo server).
pub struct Webuzo;
/// CWP (the export the panel makes on a CWP server).
pub struct Cwp;
/// DirectAdmin (the export the panel makes on a DirectAdmin server).
pub struct Directadmin;
/// VestaCP or HestiaCP (the export the panel makes on such a server).
pub struct Vestacp;
/// Plesk (the export the panel makes on a Plesk server).
pub struct Plesk;
/// ISPConfig (the export the panel makes on an ISPConfig server).
pub struct Ispconfig;
/// InterWorx (the export the panel makes on an InterWorx server).
pub struct Interworx;

impl ImportSource for Cpanel {
    fn kind(&self) -> SourceKind {
        SourceKind::Cpanel
    }
    fn detect(&self, a: &Archive) -> bool {
        cpanel::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        cpanel::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        cpanel::parse(a)
    }
}

impl ImportSource for Cyberpanel {
    fn kind(&self) -> SourceKind {
        SourceKind::Cyberpanel
    }
    fn detect(&self, a: &Archive) -> bool {
        cyberpanel::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        cyberpanel::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        cyberpanel::parse(a)
    }
}

impl ImportSource for Webuzo {
    fn kind(&self) -> SourceKind {
        SourceKind::Webuzo
    }
    fn detect(&self, a: &Archive) -> bool {
        webuzo::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        webuzo::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        webuzo::parse(a)
    }
}

impl ImportSource for Cwp {
    fn kind(&self) -> SourceKind {
        SourceKind::Cwp
    }
    fn detect(&self, a: &Archive) -> bool {
        cwp::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        cwp::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        cwp::parse(a)
    }
}

impl ImportSource for Directadmin {
    fn kind(&self) -> SourceKind {
        SourceKind::Directadmin
    }
    fn detect(&self, a: &Archive) -> bool {
        directadmin::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        directadmin::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        directadmin::parse(a)
    }
}

impl ImportSource for Vestacp {
    fn kind(&self) -> SourceKind {
        SourceKind::Vestacp
    }
    fn detect(&self, a: &Archive) -> bool {
        vestacp::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        vestacp::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        vestacp::parse(a)
    }
}

impl ImportSource for Plesk {
    fn kind(&self) -> SourceKind {
        SourceKind::Plesk
    }
    fn detect(&self, a: &Archive) -> bool {
        plesk::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        plesk::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        plesk::parse(a)
    }
}

impl ImportSource for Ispconfig {
    fn kind(&self) -> SourceKind {
        SourceKind::Ispconfig
    }
    fn detect(&self, a: &Archive) -> bool {
        ispconfig::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        ispconfig::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        ispconfig::parse(a)
    }
}

impl ImportSource for Interworx {
    fn kind(&self) -> SourceKind {
        SourceKind::Interworx
    }
    fn detect(&self, a: &Archive) -> bool {
        interworx::detect(a)
    }
    fn keep_home(&self, path: &str) -> bool {
        interworx::keep_home(path)
    }
    fn parse(&self, a: &Archive) -> Result<ImportModel, ImportError> {
        interworx::parse(a)
    }
}

/// Every source this build can read.
#[must_use]
pub fn sources() -> Vec<Box<dyn ImportSource>> {
    vec![
        Box::new(Webuzo),
        Box::new(Cwp),
        Box::new(Directadmin),
        Box::new(Vestacp),
        Box::new(Plesk),
        Box::new(Ispconfig),
        Box::new(Interworx),
        Box::new(Cpanel),
        Box::new(Cyberpanel),
    ]
}

/// Reads a backup of any supported panel: scans the archive and lets the source that
/// recognises it read it. The model is checked before it is returned.
///
/// # Errors
/// [`ImportError`].
pub fn read_backup<R: Read>(reader: R, limits: Limits) -> Result<ImportModel, ImportError> {
    let all = sources();
    let archive = Archive::scan(reader, limits, |p| all.iter().any(|s| s.keep_home(p)))?;
    let source = all
        .iter()
        .find(|s| s.detect(&archive))
        .ok_or(ImportError::Unrecognised)?;
    let model = source.parse(&archive)?;
    model.validate()?;
    Ok(model)
}
