use crate::{
    CatalogDll, CoreError, DllInspector, DllKind, DllVersion, ReleaseId, SignatureStatus,
    TrustPolicy, TrustReport, TrustVerifier, copy_flush_hash, hash_file, hex_hash, lock_store,
    read_versioned_json, same_file_name, write_versioned_json,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
};

pub const MAX_IMPORTED_DLL_BYTES: u64 = 256 * 1024 * 1024;
const IMPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportedDllRecord {
    pub file_name: OsString,
    pub version: DllVersion,
    pub sha256: [u8; 32],
    pub signer: String,
    pub imported_unix: i64,
    pub content_path: PathBuf,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportIndex {
    pub records: Vec<ImportedDllRecord>,
}

pub struct ImportStore {
    root: PathBuf,
}

impl ImportStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Validates and stores one NVIDIA-signed x86-64 managed DLL.
    ///
    /// # Errors
    /// Returns an error when any name, size, PE, version, trust, publisher,
    /// hashing, copying, or persistence check fails.
    pub fn import(
        &self,
        source: &Path,
        inspector: &dyn DllInspector,
        verifier: &dyn TrustVerifier,
        imported_unix: i64,
    ) -> Result<ImportedDllRecord, CoreError> {
        let file_name = source
            .file_name()
            .ok_or_else(|| CoreError::Validation("import has no file name".into()))?;
        if DllKind::classify(file_name).is_none() {
            return Err(CoreError::Validation(
                "file name is not a managed NVIDIA DLL".into(),
            ));
        }
        if source.metadata()?.len() > MAX_IMPORTED_DLL_BYTES {
            return Err(CoreError::Validation(
                "import exceeds the 256 MiB limit".into(),
            ));
        }
        let metadata = inspector.inspect(source)?;
        if !metadata.x86_64 {
            return Err(CoreError::Validation(
                "import is not an x86-64 PE DLL".into(),
            ));
        }
        let _version = metadata
            .version
            .ok_or_else(|| CoreError::Validation("import has no version resource".into()))?;
        check_dll_identity(inspector, source, file_name)?;
        let trust = verifier.verify(source, TrustPolicy::Strict)?;
        if let Some(problem) = nvidia_trust_problem(&trust) {
            return Err(CoreError::Validation(format!(
                "the DLL cannot be imported: {problem}"
            )));
        }
        let sha256 = hash_file(source)?;
        let objects = self.root.join("objects");
        fs::create_dir_all(&objects)?;
        let content_path = objects.join(hex_hash(sha256));
        // An object already there is kept only when it is intact. A damaged
        // one is replaced, so importing the same DLL again repairs it.
        if hash_file(&content_path).ok() != Some(sha256) {
            // The copy commits only once its hash matches, so the object
            // path never holds partial or unexpected bytes.
            copy_flush_hash(source, &content_path, sha256)?;
        }
        let stored_metadata = inspector.inspect(&content_path)?;
        if !stored_metadata.x86_64 || stored_metadata.sha256 != sha256 {
            return Err(CoreError::Validation(
                "stored import failed PE or hash validation".into(),
            ));
        }
        let version = stored_metadata
            .version
            .ok_or_else(|| CoreError::Validation("stored import has no version resource".into()))?;
        check_dll_identity(inspector, &content_path, file_name)?;
        let stored_trust = verifier.verify(&content_path, TrustPolicy::Strict)?;
        if let Some(problem) = nvidia_trust_problem(&stored_trust) {
            return Err(CoreError::Validation(format!(
                "the stored copy of the DLL failed its checks: {problem}"
            )));
        }
        let signer = stored_trust.signer.unwrap_or_default();
        let record = ImportedDllRecord {
            file_name: file_name.to_os_string(),
            version,
            sha256,
            signer,
            imported_unix,
            content_path,
        };
        // The raw index: a record that fails validation stays as it was and is
        // left out when the index is next loaded, and it does not block this
        // import. Importing the same DLL again replaces it. The lock keeps a
        // second window's import or removal from being lost.
        let _lock = lock_store(&self.root)?;
        let mut index = self.load_index()?;
        if let Some(existing) = index.records.iter_mut().find(|item| item.sha256 == sha256) {
            existing.clone_from(&record);
        } else {
            index.records.push(record.clone());
        }
        write_versioned_json(&self.root.join("index.json"), IMPORT_SCHEMA_VERSION, &index)?;
        Ok(record)
    }

    /// Loads the import index or an empty index when absent.
    ///
    /// # Errors
    /// Returns an error when the index cannot be read or validated.
    pub fn load_index(&self) -> Result<ImportIndex, CoreError> {
        let path = self.root.join("index.json");
        if path.exists() {
            read_versioned_json(&path, IMPORT_SCHEMA_VERSION)
        } else {
            Ok(ImportIndex::default())
        }
    }

    /// Loads the import index and revalidates every object before reuse.
    /// Returns the records that pass, and one line for each that does not:
    /// a damaged import is left out without hiding the others.
    ///
    /// # Errors
    /// Returns an error when the index itself cannot be read.
    pub fn load_validated_index(
        &self,
        inspector: &dyn DllInspector,
        verifier: &dyn TrustVerifier,
    ) -> Result<(ImportIndex, Vec<String>), CoreError> {
        let mut index = self.load_index()?;
        let mut rejected = Vec::new();
        index.records.retain(
            |record| match self.validate_record(record, inspector, verifier) {
                Ok(()) => true,
                Err(error) => {
                    rejected.push(format!(
                        "{} {}: {error}",
                        record.file_name.to_string_lossy(),
                        record.version
                    ));
                    false
                }
            },
        );
        Ok((index, rejected))
    }

    /// Checks that one record's object is inside the store, and that its name,
    /// hash, PE metadata, version, and NVIDIA signature still agree.
    fn validate_record(
        &self,
        record: &ImportedDllRecord,
        inspector: &dyn DllInspector,
        verifier: &dyn TrustVerifier,
    ) -> Result<(), CoreError> {
        if DllKind::classify(&record.file_name).is_none() {
            return Err(CoreError::Validation(
                "import index contains an unmanaged DLL name".into(),
            ));
        }
        let expected_path = self.root.join("objects").join(hex_hash(record.sha256));
        if record.content_path != expected_path
            || !expected_path.is_file()
            || expected_path.metadata()?.len() > MAX_IMPORTED_DLL_BYTES
            || hash_file(&expected_path)? != record.sha256
        {
            return Err(CoreError::Validation(
                "import index object path or hash is invalid".into(),
            ));
        }
        let metadata = inspector.inspect(&expected_path)?;
        if !metadata.x86_64
            || metadata.version != Some(record.version)
            || metadata.sha256 != record.sha256
        {
            return Err(CoreError::Validation(
                "import index object metadata is invalid".into(),
            ));
        }
        check_dll_identity(inspector, &expected_path, &record.file_name)?;
        let trust = verifier.verify(&expected_path, TrustPolicy::Strict)?;
        if let Some(problem) = nvidia_trust_problem(&trust) {
            return Err(CoreError::Validation(problem.into()));
        }
        Ok(())
    }

    /// Removes one imported object and its index entry.
    ///
    /// # Errors
    /// Returns an error when deletion or persistence fails.
    pub fn remove(&self, sha256: [u8; 32]) -> Result<(), CoreError> {
        let _lock = lock_store(&self.root)?;
        let mut index = self.load_index()?;
        index.records.retain(|record| record.sha256 != sha256);
        let object = self.root.join("objects").join(hex_hash(sha256));
        if object.exists() {
            fs::remove_file(object)?;
        }
        write_versioned_json(&self.root.join("index.json"), IMPORT_SCHEMA_VERSION, &index)
    }
}

/// Why a trust report does not prove an NVIDIA signature, worded for the
/// user, or `None` when it does.
///
/// A file whose revocation check could not run is never trusted under the
/// strict policy, but it gets its own reason, because connecting to the
/// internet fixes it.
#[must_use]
pub fn nvidia_trust_problem(trust: &TrustReport) -> Option<&'static str> {
    match trust.signature {
        SignatureStatus::Trusted if trust.signer.as_deref().is_some_and(is_nvidia_signer) => None,
        SignatureStatus::Trusted => Some("it is not signed by NVIDIA Corporation"),
        SignatureStatus::RevocationOffline => {
            Some("revocation could not be checked (offline). Connect to the internet and try again")
        }
        SignatureStatus::Unsigned => Some("it is not signed"),
        SignatureStatus::Untrusted | SignatureStatus::Unavailable => {
            Some("its signature is not trusted")
        }
    }
}

/// The strings in a DLL's version resource that identify it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VersionNames {
    pub original_file_name: Option<String>,
    pub internal_name: Option<String>,
    pub product_name: Option<String>,
}

/// The `ProductName` of each NGX DLL. `InternalName` cannot identify them:
/// Super Resolution and Ray Reconstruction both use `DLSS`.
const NGX_PRODUCTS: &[(&str, &str)] = &[
    ("NVIDIA DEEPDVC", "nvngx_deepdvc.dll"),
    ("NVIDIA Deep Learning SuperSampling", "nvngx_dlss.dll"),
    ("NVIDIA DLSS Ray Reconstruction", "nvngx_dlssd.dll"),
    ("NVIDIA DLSS-G", "nvngx_dlssg.dll"),
    ("NVIDIA DLSS-G MFGLW", "nvngx_dlssg.dll"),
];

/// The `ProductName` values Streamline DLLs use.
const STREAMLINE_PRODUCTS: &[&str] = &[
    "NVIDIA STREAMLINE",
    "NVIDIA STREAMLINE PRODUCTION",
    "NVIDIA STREAMLINE DEVELOPMENT",
];

impl VersionNames {
    /// The file name of the DLL these strings describe, or `None` when they
    /// do not identify one.
    ///
    /// NVIDIA's DLLs hold a build label in `OriginalFilename`, such as
    /// `CL 38955375` or `SHA: b742680bf v2.14.16-rc2`. This held for every
    /// release DLL in the public `NVIDIA/DLSS` tags from 2.2.1 to 310.9.16 and
    /// the `NVIDIA-RTX/Streamline` tags from 1.0.0 to 2.14.16, where the
    /// `ProductName` and `InternalName` rules below were checked. A label is
    /// ignored, but an `OriginalFilename` that names a DLL decides.
    ///
    /// One DLL cannot be told apart this way. NVIDIA labelled the
    /// `sl.imgui.dll` in Streamline 2.0.0 and 2.0.1 as `SL.NIS` in every
    /// string, so it identifies as `sl.nis.dll`.
    #[must_use]
    pub fn file_name(&self) -> Option<String> {
        if let Some(original) = &self.original_file_name
            && Path::new(original)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"))
        {
            return Some(original.clone());
        }
        let product = self.product_name.as_deref()?;
        if let Some((_, file_name)) = NGX_PRODUCTS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(product))
        {
            return Some((*file_name).to_owned());
        }
        if !STREAMLINE_PRODUCTS
            .iter()
            .any(|name| name.eq_ignore_ascii_case(product))
        {
            return None;
        }
        let internal = self.internal_name.as_deref()?.to_ascii_lowercase();
        match internal.as_str() {
            "sl.dlss_rr" => Some("sl.dlss_d.dll".into()),
            _ if internal.starts_with("sl.") => Some(format!("{internal}.dll")),
            _ => None,
        }
    }
}

/// Checks that the strings in a DLL's version resource identify it as
/// `expected`, ignoring ASCII case.
///
/// The name the user gave the file decides which installed DLL an import can
/// replace. A renamed DLL, such as Frame Generation saved as
/// `nvngx_dlss.dll`, is refused, and so is one that cannot be identified.
/// Anyone can write these strings, so they prove nothing without the NVIDIA
/// signature that every caller also requires.
///
/// # Errors
/// Returns an error when the version resource cannot be read, does not
/// identify the DLL, or identifies it as another one.
pub fn check_dll_identity(
    inspector: &dyn DllInspector,
    path: &Path,
    expected: &OsStr,
) -> Result<(), CoreError> {
    match inspector.version_names(path)?.file_name() {
        Some(actual) if same_file_name(OsStr::new(&actual), expected) => Ok(()),
        Some(actual) => Err(CoreError::Validation(format!(
            "the DLL's version resource identifies it as {actual}, not {}",
            expected.to_string_lossy()
        ))),
        None => Err(CoreError::Validation(format!(
            "the DLL's version resource does not identify it as {}",
            expected.to_string_lossy()
        ))),
    }
}

#[must_use]
pub fn is_nvidia_signer(subject: &str) -> bool {
    subject.eq_ignore_ascii_case("NVIDIA Corporation")
}

#[must_use]
pub fn imported_release_id(hash: [u8; 32]) -> ReleaseId {
    ReleaseId(format!("import:{}", hex_hash(hash)))
}

#[must_use]
pub fn is_imported_release(id: &ReleaseId) -> bool {
    id.0.starts_with("import:")
}

#[must_use]
pub fn imported_catalog_dlls(index: &ImportIndex) -> Vec<CatalogDll> {
    index
        .records
        .iter()
        .map(|record| CatalogDll {
            file_name: record.file_name.clone(),
            version: record.version,
            sha256: record.sha256,
            source: record.content_path.clone(),
            release: imported_release_id(record.sha256),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DllMetadata, RevocationStatus, SignatureStatus, TrustReport};
    use sha2::{Digest, Sha256};

    struct Inspector {
        x64: bool,
        version: bool,
        /// The version strings every inspected file reports.
        names: VersionNames,
    }
    impl DllInspector for Inspector {
        fn inspect(&self, path: &Path) -> Result<DllMetadata, CoreError> {
            let bytes = fs::read(path)?;
            Ok(DllMetadata {
                version: self.version.then(|| DllVersion::new(3, 7, 10, 0)),
                sha256: Sha256::digest(bytes).into(),
                signature: SignatureStatus::Trusted,
                x86_64: self.x64,
            })
        }

        fn version_names(&self, _path: &Path) -> Result<VersionNames, CoreError> {
            Ok(self.names.clone())
        }
    }

    fn names(original: &str, internal: &str, product: &str) -> VersionNames {
        VersionNames {
            original_file_name: Some(original.into()),
            internal_name: Some(internal.into()),
            product_name: Some(product.into()),
        }
    }

    /// The strings in the `nvngx_dlss.dll` of Streamline 2.14.16.
    fn super_resolution() -> VersionNames {
        names("CL 38955375", "DLSS", "NVIDIA Deep Learning SuperSampling")
    }

    struct Trust {
        status: SignatureStatus,
        subject: Option<String>,
    }
    impl TrustVerifier for Trust {
        fn verify(&self, _path: &Path, _policy: TrustPolicy) -> Result<TrustReport, CoreError> {
            Ok(TrustReport {
                signature: self.status,
                signer: self.subject.clone(),
                revocation: if self.status == SignatureStatus::Trusted {
                    RevocationStatus::Verified
                } else {
                    RevocationStatus::NotVerified
                },
                native_failure: None,
            })
        }
    }

    #[test]
    fn imports_only_trusted_nvidia_x64_versioned_managed_dlls() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("nvngx_dlss.dll");
        fs::write(&source, b"dll bytes").unwrap();
        let store = ImportStore::new(directory.path().join("imports"));
        let inspector = Inspector {
            x64: true,
            version: true,
            names: super_resolution(),
        };
        let trusted = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        let first = store.import(&source, &inspector, &trusted, 42).unwrap();
        let second = store.import(&source, &inspector, &trusted, 42).unwrap();
        assert_eq!(first, second);
        assert_eq!(store.load_index().unwrap().records.len(), 1);

        let wrong = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Evil Corp".into()),
        };
        assert!(store.import(&source, &inspector, &wrong, 42).is_err());
        let missing_subject = Trust {
            status: SignatureStatus::Trusted,
            subject: None,
        };
        assert!(
            store
                .import(&source, &inspector, &missing_subject, 42)
                .is_err()
        );
        let untrusted = Trust {
            status: SignatureStatus::Untrusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        assert!(store.import(&source, &inspector, &untrusted, 42).is_err());
        assert!(
            store
                .import(
                    &source,
                    &Inspector {
                        x64: false,
                        version: true,
                        names: super_resolution(),
                    },
                    &trusted,
                    42
                )
                .is_err()
        );
        assert!(
            store
                .import(
                    &source,
                    &Inspector {
                        x64: true,
                        version: false,
                        names: super_resolution(),
                    },
                    &trusted,
                    42
                )
                .is_err()
        );
    }

    #[test]
    fn identifies_each_dll_by_the_strings_nvidia_writes() {
        const STREAMLINE: &str = "NVIDIA STREAMLINE PRODUCTION";
        for (file_name, original, internal, product) in [
            // NGX, oldest to newest where the strings changed.
            (
                "nvngx_dlss.dll",
                "CL 38955375",
                "DLSSv2",
                "NVIDIA Deep Learning SuperSampling",
            ),
            (
                "nvngx_dlss.dll",
                "CL 38955375",
                "DLSSv3",
                "NVIDIA Deep Learning SuperSampling",
            ),
            (
                "nvngx_dlss.dll",
                "CL 38955375",
                "DLSS",
                "NVIDIA Deep Learning SuperSampling",
            ),
            (
                "nvngx_dlssd.dll",
                "CL 39061540",
                "DLSS",
                "NVIDIA DLSS Ray Reconstruction",
            ),
            ("nvngx_dlssg.dll", "CL 39026150", "DLSS-G", "NVIDIA DLSS-G"),
            (
                "nvngx_dlssg.dll",
                "CL 39026150",
                "DLSS-G",
                "NVIDIA DLSS-G MFGLW",
            ),
            (
                "nvngx_deepdvc.dll",
                "CL 38955375",
                "DEEPDVC",
                "NVIDIA DEEPDVC",
            ),
            // Streamline.
            (
                "sl.common.dll",
                "SHA: b742680bf v2.14.16-rc2",
                "SL.COMMON",
                STREAMLINE,
            ),
            (
                "sl.common.dll",
                "SHA: b742680bf",
                "SL.COMMON",
                "NVIDIA STREAMLINE",
            ),
            (
                "sl.imgui.dll",
                "SHA: b742680bf",
                "SL.IMGUI",
                "NVIDIA STREAMLINE DEVELOPMENT",
            ),
            ("sl.directsr.dll", "SHA: 1", "SL.DirectSR", STREAMLINE),
            ("sl.dlss.dll", "SHA: 1", "SL.DLSS", STREAMLINE),
            ("sl.dlss_d.dll", "SHA: 1", "SL.DLSS_RR", STREAMLINE),
            ("sl.dlss_g.dll", "SHA: 1", "SL.DLSS_G", STREAMLINE),
        ] {
            let actual = names(original, internal, product).file_name();
            assert_eq!(actual.as_deref(), Some(file_name), "{internal} / {product}");
        }
    }

    #[test]
    fn strings_that_do_not_identify_a_dll_give_no_name() {
        for (internal, product) in [
            ("DLSS", "NVIDIA Something New"),
            ("DLSS", ""),
            // A Streamline name counts only with a Streamline product, and the
            // other way round.
            ("SL.DLSS", "Some Other Product"),
            ("DLSS", "NVIDIA STREAMLINE PRODUCTION"),
            // A longer product name is not a match.
            ("DLSS", "NVIDIA Deep Learning SuperSampling Tool"),
        ] {
            let actual = names("CL 1", internal, product).file_name();
            assert_eq!(actual, None, "{internal} / {product}");
        }
        assert_eq!(VersionNames::default().file_name(), None);
        let no_internal_name = VersionNames {
            internal_name: None,
            ..names("SHA: 1", "", "NVIDIA STREAMLINE PRODUCTION")
        };
        assert_eq!(no_internal_name.file_name(), None);
    }

    #[test]
    fn an_original_file_name_that_names_a_dll_decides() {
        let mut strings = super_resolution();
        strings.original_file_name = Some("nvngx_dlssg.DLL".into());
        assert_eq!(strings.file_name().as_deref(), Some("nvngx_dlssg.DLL"));
        // A DLL this app has no strings for is still identified by its name.
        let other = names("nvngx_other.dll", "Other", "NVIDIA Other");
        assert_eq!(other.file_name().as_deref(), Some("nvngx_other.dll"));
    }

    #[test]
    fn rejects_a_renamed_dll_and_one_that_cannot_be_identified() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("NVNGX_DLSS.DLL");
        fs::write(&source, b"dll bytes").unwrap();
        let store = ImportStore::new(directory.path().join("imports"));
        let trusted = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        let inspector = |names| Inspector {
            x64: true,
            version: true,
            names,
        };
        let frame_generation = || names("CL 39026150", "DLSS-G", "NVIDIA DLSS-G MFGLW");
        // Shares its `InternalName` with Super Resolution.
        let ray_reconstruction = || names("CL 39061540", "DLSS", "NVIDIA DLSS Ray Reconstruction");
        // Other DLLs renamed to the Super Resolution file name.
        for (renamed, actual) in [
            (frame_generation(), "nvngx_dlssg.dll"),
            (ray_reconstruction(), "nvngx_dlssd.dll"),
            (
                names("SHA: 1", "SL.DLSS", "NVIDIA STREAMLINE PRODUCTION"),
                "sl.dlss.dll",
            ),
            (
                names(
                    "nvngx_dlssg.dll",
                    "DLSS",
                    "NVIDIA Deep Learning SuperSampling",
                ),
                "nvngx_dlssg.dll",
            ),
        ] {
            let error = store
                .import(&source, &inspector(renamed), &trusted, 1)
                .unwrap_err()
                .to_string();
            assert!(error.contains(actual), "{error}");
        }
        for unidentified in [
            VersionNames::default(),
            names("CL 1", "DLSS", "NVIDIA Something New"),
        ] {
            assert!(
                store
                    .import(&source, &inspector(unidentified), &trusted, 1)
                    .is_err()
            );
        }
        assert_eq!(store.load_index().unwrap().records.len(), 0);
        assert!(!directory.path().join("imports/objects").exists());

        // Matching strings do not replace the signature check.
        let unsigned = Trust {
            status: SignatureStatus::Unsigned,
            subject: None,
        };
        assert!(
            store
                .import(&source, &inspector(super_resolution()), &unsigned, 1)
                .is_err()
        );
        // The case of the name does not matter.
        store
            .import(&source, &inspector(super_resolution()), &trusted, 1)
            .unwrap();

        // An index record whose object is another DLL is left out.
        let (index, rejected) = store
            .load_validated_index(&inspector(ray_reconstruction()), &trusted)
            .unwrap();
        assert_eq!(index.records.len(), 0);
        assert_eq!(rejected.len(), 1);
        // It comes back when its strings identify it, as imports from before
        // 1.5.0 do.
        let (index, rejected) = store
            .load_validated_index(&inspector(super_resolution()), &trusted)
            .unwrap();
        assert_eq!(index.records.len(), 1);
        assert_eq!(rejected, Vec::<String>::new());
    }

    #[test]
    fn an_offline_revocation_check_is_named_in_the_rejection() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("nvngx_dlss.dll");
        fs::write(&source, b"dll bytes").unwrap();
        let store = ImportStore::new(directory.path().join("imports"));
        let inspector = Inspector {
            x64: true,
            version: true,
            names: super_resolution(),
        };
        let offline = Trust {
            status: SignatureStatus::RevocationOffline,
            subject: Some("NVIDIA Corporation".into()),
        };
        let error = store
            .import(&source, &inspector, &offline, 1)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("revocation could not be checked (offline)"),
            "{error}"
        );

        let trusted = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        store.import(&source, &inspector, &trusted, 1).unwrap();
        let (index, rejected) = store.load_validated_index(&inspector, &offline).unwrap();
        assert_eq!(index.records.len(), 0);
        assert!(rejected[0].contains("(offline)"), "{rejected:?}");
    }

    #[test]
    fn concurrent_imports_keep_every_record() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("imports");
        let inspector = Inspector {
            x64: true,
            version: true,
            names: super_resolution(),
        };
        let trusted = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        std::thread::scope(|scope| {
            for index in 0..8_u8 {
                let (root, inspector, trusted) = (&root, &inspector, &trusted);
                let folder = directory.path().join(format!("source-{index}"));
                scope.spawn(move || {
                    fs::create_dir_all(&folder).unwrap();
                    let source = folder.join("nvngx_dlss.dll");
                    fs::write(&source, [index; 16]).unwrap();
                    // Each thread has its own store value, as two processes would.
                    ImportStore::new(root)
                        .import(&source, inspector, trusted, 1)
                        .unwrap();
                });
            }
        });
        assert_eq!(
            ImportStore::new(&root).load_index().unwrap().records.len(),
            8
        );
    }

    #[test]
    fn rejects_unmanaged_and_oversize_imports_before_inspection() {
        let directory = tempfile::tempdir().unwrap();
        let store = ImportStore::new(directory.path().join("imports"));
        let inspector = Inspector {
            x64: true,
            version: true,
            names: super_resolution(),
        };
        let trusted = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        let unmanaged = directory.path().join("dxgi.dll");
        fs::write(&unmanaged, b"dll").unwrap();
        assert!(store.import(&unmanaged, &inspector, &trusted, 1).is_err());

        let oversize = directory.path().join("nvngx_dlss.dll");
        fs::File::create(&oversize)
            .unwrap()
            .set_len(MAX_IMPORTED_DLL_BYTES + 1)
            .unwrap();
        assert!(store.import(&oversize, &inspector, &trusted, 1).is_err());
    }

    #[test]
    fn a_damaged_import_hides_only_itself() {
        let directory = tempfile::tempdir().unwrap();
        let store = ImportStore::new(directory.path().join("imports"));
        let inspector = Inspector {
            x64: true,
            version: true,
            names: super_resolution(),
        };
        let trusted = Trust {
            status: SignatureStatus::Trusted,
            subject: Some("NVIDIA Corporation".into()),
        };
        let import = |name: &str, bytes: &[u8]| {
            let folder = directory.path().join(name);
            fs::create_dir_all(&folder).unwrap();
            let source = folder.join("nvngx_dlss.dll");
            fs::write(&source, bytes).unwrap();
            store.import(&source, &inspector, &trusted, 1).unwrap()
        };
        let damaged = import("a", b"first dll");
        let kept = import("b", b"second dll");
        fs::write(&damaged.content_path, b"changed on disk").unwrap();

        let (index, rejected) = store.load_validated_index(&inspector, &trusted).unwrap();
        assert_eq!(index.records, std::slice::from_ref(&kept));
        assert_eq!(rejected.len(), 1, "{rejected:?}");

        // A new import still works, and the damaged record stays out.
        let added = import("c", b"third dll");
        let (index, rejected) = store.load_validated_index(&inspector, &trusted).unwrap();
        assert_eq!(index.records, [kept.clone(), added.clone()]);
        assert_eq!(rejected.len(), 1);

        // Importing the damaged DLL again repairs it.
        let repaired = import("d", b"first dll");
        assert_eq!(fs::read(&repaired.content_path).unwrap(), b"first dll");
        let (index, rejected) = store.load_validated_index(&inspector, &trusted).unwrap();
        assert_eq!(index.records, [repaired, kept, added]);
        assert_eq!(rejected, Vec::<String>::new());
    }

    #[test]
    fn import_index_round_trips_and_rejects_other_schemas() {
        let directory = tempfile::tempdir().unwrap();
        let store = ImportStore::new(directory.path().join("imports"));
        let index = ImportIndex {
            records: vec![ImportedDllRecord {
                file_name: "nvngx_dlss.dll".into(),
                version: DllVersion::new(3, 7, 10, 0),
                sha256: [7; 32],
                signer: "NVIDIA Corporation".into(),
                imported_unix: 1,
                content_path: "object".into(),
            }],
        };
        write_versioned_json(&directory.path().join("imports/index.json"), 1, &index).unwrap();
        assert_eq!(store.load_index().unwrap(), index);
        write_versioned_json(&directory.path().join("imports/index.json"), 2, &index).unwrap();
        assert!(store.load_index().is_err());
    }

    #[test]
    fn imported_catalog_entries_resolve_profiles() {
        let record = ImportedDllRecord {
            file_name: "nvngx_dlss.dll".into(),
            version: DllVersion::new(3, 7, 10, 0),
            sha256: [7; 32],
            signer: "NVIDIA Corporation".into(),
            imported_unix: 1,
            content_path: PathBuf::from("object"),
        };
        let catalog = imported_catalog_dlls(&ImportIndex {
            records: vec![record],
        });
        assert!(is_imported_release(&catalog[0].release));
        let installed = crate::DllInstallation {
            id: crate::DllInstallationId("dll".into()),
            game_id: crate::GameId("game".into()),
            path: PathBuf::from("game/nvngx_dlss.dll"),
            file_name: "nvngx_dlss.dll".into(),
            metadata: DllMetadata {
                version: Some(DllVersion::new(3, 5, 0, 0)),
                sha256: [3; 32],
                signature: SignatureStatus::Trusted,
                x86_64: true,
            },
        };
        let mut profile = crate::TargetProfile::default();
        profile.targets.insert(
            installed.id.clone(),
            crate::DesiredDll::Cached {
                release: catalog[0].release.clone(),
                sha256: catalog[0].sha256,
            },
        );
        let plan =
            crate::plan_target_profile("preview", &[installed], &[], &catalog, &[], &profile)
                .unwrap();
        assert_eq!(plan.swaps.len(), 1);
        assert_eq!(plan.swaps[0].source_path, PathBuf::from("object"));
        assert!(is_nvidia_signer("nvidia corporation"));
        assert!(!is_nvidia_signer("NVIDIA Corporation LLC"));
    }
}
