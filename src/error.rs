//! Error type for the crate.

use std::path::PathBuf;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// All the ways catalog access can fail.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// I/O error while opening/reading a file.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Low-level HDF5 parsing error.
    #[error("hdf5 error: {0}")]
    Hdf5(#[from] hdf5_pure::Error),

    /// MATLAB .mat parsing error.
    #[error("mat error: {0}")]
    Mat(#[from] consus_mat::MatError),

    /// A required file is missing.
    #[error("file not found: {0}")]
    FileNotFound(PathBuf),

    /// A required dataset is missing from an HDF5 file.
    #[error("dataset `{dataset}` not found in `{file}`")]
    DatasetNotFound {
        /// File path.
        file: PathBuf,
        /// Dataset name.
        dataset: String,
    },

    /// A required variable is missing from a .mat metadata file.
    #[error("variable `{variable}` not found in `{file}`")]
    VariableNotFound {
        /// File path.
        file: PathBuf,
        /// Variable name.
        variable: String,
    },

    /// The on-disk layout of a dataset cannot be interpreted.
    #[error("unsupported dataset layout in `{file}` / `{dataset}`: {message}")]
    UnsupportedLayout {
        /// File path.
        file: PathBuf,
        /// Dataset name.
        dataset: String,
        /// What is wrong with the layout.
        message: String,
    },

    /// Caller passed an invalid parameter.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Generic catch-all with context.
    #[error("{context}: {message}")]
    Other {
        /// What was being attempted.
        context: String,
        /// What went wrong.
        message: String,
    },
}

impl Error {
    /// Attach context to any error.
    pub fn context<C: Into<String>, M: Into<String>>(context: C, message: M) -> Self {
        Error::Other {
            context: context.into(),
            message: message.into(),
        }
    }
}
