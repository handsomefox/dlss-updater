//! Windows implementations. All registry paths are compile-time constants and
//! elevated plans can select only the allowlisted tool ID.

use dlss_core::{
    AtomicFileReplacer, BackupStore, BatchResult, CoreError, DLSS_INDICATOR_TOOL_ID,
    DiscoveryOutcome, DiscoveryStatus, DllInspector, DllMetadata, DllStructure, DllVersion,
    ElevatedFilePlan, ElevatedHelperPlan, GameId, GameInstall, GameLocator, HelperSource,
    HelperStores, KnownDirectories, NativeTrustFailure, OperationPlan, PlannedSwap,
    PlatformCapabilities, PrivilegeBroker, RegistryValueSnapshot, RegistryView, RevocationStatus,
    SignatureStatus, StoreDiscoveryReport, StoreKind, SystemToolDefinition, SystemToolId,
    SystemToolProvider, SystemToolScope, SystemToolState, ToolChangePlan, ToolChangeResult,
    ToolRestorePoint, TrustPolicy, TrustReport, TrustVerifier, VersionNames, check_dll_identity,
    execute_plan, hash_file, hex_hash, identify_helper_source, indicator_state, is_custom_root,
    now_unix, nvidia_trust_problem, read_versioned_json_bytes, validate_indicator_restore,
    write_versioned_json,
};
use object::Object;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsString, c_void},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{
            CERT_E_REVOCATION_FAILURE, CRYPT_E_REVOCATION_OFFLINE, HANDLE, HWND,
            TRUST_E_NOSIGNATURE,
        },
        Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW},
        Security::WinTrust::{
            WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
            WINTRUST_DATA_PROVIDER_FLAGS, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
            WTD_REVOCATION_CHECK_CHAIN, WTD_REVOKE_NONE, WTD_REVOKE_WHOLECHAIN,
            WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
            WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain,
            WTHelperProvDataFromStateData, WinVerifyTrust,
        },
        Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY},
        Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, MOVE_FILE_FLAGS,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, VS_FIXEDFILEINFO,
            VerQueryValueW,
        },
        System::Com::CoTaskMemFree,
        System::Threading::{
            OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
    core::{HRESULT, PCWSTR, PWSTR},
};
use windows_registry::{CURRENT_USER, LOCAL_MACHINE, Type};

const NGX_KEY: &str = r"SOFTWARE\NVIDIA Corporation\Global\NGXCore";
const INDICATOR_VALUE: &str = "ShowDlssIndicator";
const KEY_WOW64_64KEY: u32 = 0x0100;
const KEY_WOW64_32KEY: u32 = 0x0200;

#[must_use]
pub fn capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        game_discovery: true,
        dll_versions: true,
        authenticode: true,
        atomic_replace: true,
        elevation: true,
        system_tools: true,
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn wide_text(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Wraps a handle a Win32 call returned, so it is closed exactly once.
fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: every caller passes a valid handle it owns and does not close.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

fn borrowed(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn windows_error(error: &windows::core::Error) -> CoreError {
    CoreError::Validation(error.to_string())
}

/// Like `windows_error`, but classifies "access denied" structurally so the app
/// can offer elevation instead of matching localized error strings.
fn replace_error(error: &windows::core::Error) -> CoreError {
    // HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED) == E_ACCESSDENIED (0x80070005).
    const E_ACCESSDENIED: i32 = 0x8007_0005u32.cast_signed();
    if error.code().0 == E_ACCESSDENIED {
        CoreError::PermissionDenied
    } else {
        windows_error(error)
    }
}

pub struct WindowsDllInspector;

impl DllInspector for WindowsDllInspector {
    fn inspect(&self, path: &Path) -> Result<DllMetadata, CoreError> {
        let structure = self.inspect_structure(path)?;
        Ok(DllMetadata {
            version: structure.version,
            sha256: structure.sha256,
            // The Authenticode chain evaluation dominates the cost of an
            // inspection, which is why structure-only callers exist.
            signature: WindowsTrustVerifier
                .verify(path, TrustPolicy::Strict)?
                .signature,
            x86_64: structure.x86_64,
        })
    }

    fn inspect_structure(&self, path: &Path) -> Result<DllStructure, CoreError> {
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        let object = object::File::parse(&*bytes)
            .map_err(|error| CoreError::Validation(error.to_string()))?;
        let x86_64 = object.format() == object::BinaryFormat::Pe
            && object.architecture() == object::Architecture::X86_64
            && object.kind() == object::ObjectKind::Dynamic;
        Ok(DllStructure {
            version: file_version(path)?,
            sha256: Sha256::digest(&bytes).into(),
            x86_64,
        })
    }

    fn version_names(&self, path: &Path) -> Result<VersionNames, CoreError> {
        Ok(VersionNames {
            original_file_name: version_string(path, "OriginalFilename")?,
            internal_name: version_string(path, "InternalName")?,
            product_name: version_string(path, "ProductName")?,
        })
    }
}

pub struct WindowsGameLocator;

struct StoreScan {
    games: Vec<GameInstall>,
    empty_status: DiscoveryStatus,
    detail: Option<String>,
}

impl StoreScan {
    fn report(&self, store: &str) -> StoreDiscoveryReport {
        StoreDiscoveryReport {
            store: store.into(),
            status: if self.games.is_empty() {
                self.empty_status
            } else {
                DiscoveryStatus::Found
            },
            games_found: self.games.len(),
            detail: self.detail.clone(),
        }
    }
}

impl WindowsGameLocator {
    /// Enumerates installed games from every store without opening any DLL.
    ///
    /// Store enumeration is registry and manifest work measured in
    /// milliseconds; inspecting the DLLs inside each install is what makes a
    /// full discovery expensive. Callers that only need to know *which games
    /// exist* — such as the elevated helper confirming a plan's game — use
    /// this instead of [`GameLocator::discover`].
    #[must_use]
    pub fn locate(&self) -> (Vec<GameInstall>, Vec<StoreDiscoveryReport>) {
        let steam = discover_steam();
        let epic = discover_epic();
        let gog = discover_gog();
        let reports = vec![
            steam.report("Steam"),
            epic.report("Epic"),
            gog.report("GOG"),
        ];
        let mut games = Vec::new();
        games.extend(steam.games);
        games.extend(epic.games);
        games.extend(gog.games);
        games.sort_by_key(|game| game.name.to_lowercase());
        games.dedup_by(|right, left| right.id == left.id);
        for report in &reports {
            tracing::info!(store = %report.store, status = ?report.status, games = report.games_found, detail = ?report.detail, "store discovery completed");
        }
        (games, reports)
    }
}

impl GameLocator for WindowsGameLocator {
    fn discover(&self) -> Result<DiscoveryOutcome, CoreError> {
        let (mut games, reports) = self.locate();
        crate::inspect_games(&mut games, &WindowsDllInspector);
        Ok(DiscoveryOutcome { games, reports })
    }
}

fn discover_steam() -> StoreScan {
    let mut registry_errors = Vec::new();
    let steam_path = match CURRENT_USER
        .open(r"Software\Valve\Steam")
        .and_then(|key| key.get_string("SteamPath"))
    {
        Ok(path) => {
            tracing::info!(hive = "HKCU", "Steam registry path found");
            Ok(path)
        }
        Err(error) => {
            tracing::info!(hive = "HKCU", %error, "Steam registry path not found");
            if !is_missing_registry_error(error.code().0) {
                registry_errors.push(format!("HKCU: {error}"));
            }
            let fallback = LOCAL_MACHINE
                .options()
                .read()
                .access(KEY_WOW64_32KEY)
                .open(r"SOFTWARE\Valve\Steam")
                .and_then(|key| key.get_string("InstallPath"))
                .inspect(|_| tracing::info!(hive = "HKLM", "Steam registry path found"))
                .inspect_err(|error| {
                    tracing::info!(hive = "HKLM", %error, "Steam registry path not found");
                });
            if let Err(error) = &fallback
                && !is_missing_registry_error(error.code().0)
            {
                registry_errors.push(format!("HKLM: {error}"));
            }
            fallback
        }
    };
    let Ok(steam_path) = steam_path else {
        tracing::warn!("Steam registry key missing in HKCU and HKLM");
        let had_errors = !registry_errors.is_empty();
        return StoreScan {
            games: Vec::new(),
            empty_status: if had_errors {
                DiscoveryStatus::Error
            } else {
                DiscoveryStatus::NotDetected
            },
            detail: Some(if had_errors {
                registry_errors.join("; ")
            } else {
                "registry key missing (HKCU and HKLM)".into()
            }),
        };
    };
    let steam_root = PathBuf::from(steam_path);
    tracing::info!(path = %steam_root.display(), "Steam root resolved");
    let (steamapps, detail) = crate::steam_steamapps_dirs(&steam_root);
    let mut games = Vec::new();
    let mut errors = Vec::new();
    for library in steamapps {
        let manifests = crate::discovery::steam_manifests_with_errors(&library);
        tracing::info!(path = %library.display(), manifests = manifests.items.len(), errors = manifests.errors.len(), "Steam library scanned");
        for error in &manifests.errors {
            tracing::warn!(%error, "Steam manifest could not be read");
        }
        errors.extend(manifests.errors);
        for (app_id, name, root) in manifests.items {
            let id = GameId(format!("steam:{app_id}"));
            games.push(GameInstall {
                id,
                name,
                store: StoreKind::Steam,
                root,
                dlls: Vec::new(),
                inspection_errors: 0,
            });
        }
    }
    if let Some(detail) = detail {
        errors.push(detail);
    }
    let detail = (!errors.is_empty()).then(|| errors.join("; "));
    StoreScan {
        games,
        empty_status: if detail.is_some() {
            DiscoveryStatus::Error
        } else {
            DiscoveryStatus::NotDetected
        },
        detail,
    }
}

fn discover_epic() -> StoreScan {
    let directory = match WindowsKnownDirectories.program_data() {
        Ok(root) => root.join(r"Epic\EpicGamesLauncher\Data\Manifests"),
        Err(error) => {
            tracing::warn!(%error, "Epic ProgramData directory could not be resolved");
            return StoreScan {
                games: Vec::new(),
                empty_status: DiscoveryStatus::Error,
                detail: Some(error.to_string()),
            };
        }
    };
    if !directory.exists() {
        tracing::info!(path = %directory.display(), "Epic manifest directory not found");
        return StoreScan {
            games: Vec::new(),
            empty_status: DiscoveryStatus::NotDetected,
            detail: Some(format!(
                "manifest directory not found: {}",
                directory.display()
            )),
        };
    }
    let scan = crate::discovery::epic_manifests_with_errors(&directory);
    for error in &scan.errors {
        tracing::warn!(%error, "Epic manifest could not be read");
    }
    StoreScan {
        games: scan.items,
        empty_status: if scan.errors.is_empty() {
            DiscoveryStatus::NotDetected
        } else {
            DiscoveryStatus::Error
        },
        detail: (!scan.errors.is_empty()).then(|| scan.errors.join("; ")),
    }
}

fn discover_gog() -> StoreScan {
    const GOG_GAMES: &str = r"SOFTWARE\GOG.com\Games";
    let mut games = Vec::new();
    let mut errors = Vec::new();
    let mut found_registry = false;
    for (view, kind) in [
        (KEY_WOW64_64KEY, RegistryView::View64),
        (KEY_WOW64_32KEY, RegistryView::View32),
    ] {
        let parent = match LOCAL_MACHINE.options().read().access(view).open(GOG_GAMES) {
            Ok(parent) => {
                found_registry = true;
                tracing::info!(?kind, "GOG registry view found");
                parent
            }
            Err(error) => {
                tracing::info!(?kind, %error, "GOG registry view not found");
                if !is_missing_registry_error(error.code().0) {
                    errors.push(format!("{kind:?}: {error}"));
                }
                continue;
            }
        };
        let keys = match parent.keys() {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(?kind, %error, "GOG registry games could not be enumerated");
                errors.push(format!("{kind:?}: {error}"));
                continue;
            }
        };
        for key_name in keys {
            let key = match parent.open(&key_name) {
                Ok(key) => key,
                Err(error) => {
                    errors.push(format!("{kind:?}/{key_name}: {error}"));
                    continue;
                }
            };
            let path = match key.get_string("path") {
                Ok(path) => path,
                Err(error) => {
                    errors.push(format!("{kind:?}/{key_name}/path: {error}"));
                    continue;
                }
            };
            let id = key
                .get_string("gameID")
                .unwrap_or_else(|_| key_name.clone());
            let name = key
                .get_string("gameName")
                .unwrap_or_else(|_| key_name.clone());
            games.push(GameInstall {
                id: GameId(format!("gog:{id}")),
                name,
                store: StoreKind::Gog,
                root: PathBuf::from(path),
                dlls: Vec::new(),
                inspection_errors: 0,
            });
        }
    }
    let detail = if !errors.is_empty() {
        Some(errors.join("; "))
    } else if !found_registry {
        Some("registry key missing in 32-bit and 64-bit views".into())
    } else {
        None
    };
    StoreScan {
        games,
        empty_status: if errors.is_empty() {
            DiscoveryStatus::NotDetected
        } else {
            DiscoveryStatus::Error
        },
        detail,
    }
}

fn is_missing_registry_error(code: i32) -> bool {
    const FILE_NOT_FOUND: i32 = 0x8007_0002u32.cast_signed();
    const PATH_NOT_FOUND: i32 = 0x8007_0003u32.cast_signed();
    matches!(code, FILE_NOT_FOUND | PATH_NOT_FOUND)
}

#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "the version-resource calls share buffers and validated output pointers"
)]
fn file_version(path: &Path) -> Result<Option<DllVersion>, CoreError> {
    let path = wide(path);
    // SAFETY: `path` is NUL-terminated and all output buffers live across each call.
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None);
        if size == 0 {
            return Ok(None);
        }
        let data_len = usize::try_from(size)
            .map_err(|_| CoreError::Validation("version resource is too large".into()))?;
        let mut data = vec![0_u8; data_len];
        GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast())
            .map_err(|error| windows_error(&error))?;
        let mut info: *mut c_void = std::ptr::null_mut();
        let mut length = 0_u32;
        if !VerQueryValueW(
            data.as_ptr().cast(),
            windows::core::w!("\\"),
            &raw mut info,
            &raw mut length,
        )
        .as_bool()
            || info.is_null()
            || length
                < u32::try_from(size_of::<VS_FIXEDFILEINFO>())
                    .map_err(|_| CoreError::Validation("version structure is too large".into()))?
        {
            return Ok(None);
        }
        let fixed = &*info.cast::<VS_FIXEDFILEINFO>();
        Ok(Some(DllVersion::new(
            u16::try_from(fixed.dwFileVersionMS >> 16).unwrap_or_default(),
            u16::try_from(fixed.dwFileVersionMS & 0xffff).unwrap_or_default(),
            u16::try_from(fixed.dwFileVersionLS >> 16).unwrap_or_default(),
            u16::try_from(fixed.dwFileVersionLS & 0xffff).unwrap_or_default(),
        )))
    }
}

/// Reads one string, such as `OriginalFilename`, from a file's version
/// resource. Each language the resource lists is tried, then US English in
/// the two code pages resources without a language table use.
#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "the version-resource calls share one buffer and its validated output pointers"
)]
fn version_string(path: &Path, name: &str) -> Result<Option<String>, CoreError> {
    let path = wide(path);
    // SAFETY: `path` and every query key are NUL-terminated. `data` is a
    // `u16` buffer, so the pointers `VerQueryValueW` returns into it are
    // aligned for `u16`, and each slice stays within the length it reports.
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None);
        if size == 0 {
            return Ok(None);
        }
        let units = usize::try_from(size)
            .map_err(|_| CoreError::Validation("version resource is too large".into()))?
            .div_ceil(2);
        let mut data = vec![0_u16; units];
        GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast())
            .map_err(|error| windows_error(&error))?;
        let mut translations = Vec::new();
        let key = wide_text(r"\VarFileInfo\Translation");
        let mut info: *mut c_void = std::ptr::null_mut();
        let mut length = 0_u32;
        if VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(key.as_ptr()),
            &raw mut info,
            &raw mut length,
        )
        .as_bool()
            && !info.is_null()
        {
            let count = usize::try_from(length).unwrap_or_default() / 2;
            let pairs = std::slice::from_raw_parts(info.cast::<u16>(), count);
            let (pairs, _) = pairs.as_chunks::<2>();
            translations.extend(
                pairs
                    .iter()
                    .map(|&[language, code_page]| (language, code_page)),
            );
        }
        translations.extend([(0x0409, 0x04b0), (0x0409, 0x04e4)]);
        for (language, code_page) in translations {
            let key = wide_text(&format!(
                r"\StringFileInfo\{language:04x}{code_page:04x}\{name}"
            ));
            let mut value: *mut c_void = std::ptr::null_mut();
            let mut characters = 0_u32;
            if VerQueryValueW(
                data.as_ptr().cast(),
                PCWSTR(key.as_ptr()),
                &raw mut value,
                &raw mut characters,
            )
            .as_bool()
                && !value.is_null()
                && characters > 0
            {
                let text = std::slice::from_raw_parts(
                    value.cast::<u16>(),
                    usize::try_from(characters).unwrap_or_default(),
                );
                let end = text
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(text.len());
                return Ok(Some(
                    String::from_utf16_lossy(&text[..end]).trim().to_owned(),
                ));
            }
        }
        Ok(None)
    }
}

pub struct WindowsTrustVerifier;

impl TrustVerifier for WindowsTrustVerifier {
    fn verify(&self, path: &Path, policy: TrustPolicy) -> Result<TrustReport, CoreError> {
        let strict = Self::verify_once(path, true)?;
        // When the revocation service is out of reach, a second pass without
        // revocation tells an offline PC apart from a bad signature. Only the
        // official-catalog policy can accept the file on that pass.
        let fallback = if revocation_unavailable(strict.status) {
            Some(Self::verify_once(path, false)?)
        } else {
            None
        };
        Ok(resolve_trust(policy, strict, fallback))
    }
}

struct NativeTrustResult {
    status: i32,
    signer: Option<String>,
}

impl NativeTrustResult {
    fn into_report(
        self,
        revocation: RevocationStatus,
        native_failure: Option<NativeTrustFailure>,
    ) -> TrustReport {
        TrustReport {
            signature: signature_status(self.status),
            signer: self.signer,
            revocation,
            native_failure,
        }
    }
}

impl WindowsTrustVerifier {
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "the trust provider state must remain live through verification and cleanup"
    )]
    fn verify_once(path: &Path, check_revocation: bool) -> Result<NativeTrustResult, CoreError> {
        let path = wide(path);
        let file_size = u32::try_from(size_of::<WINTRUST_FILE_INFO>())
            .map_err(|_| CoreError::Validation("trust file structure is too large".into()))?;
        let data_size = u32::try_from(size_of::<WINTRUST_DATA>())
            .map_err(|_| CoreError::Validation("trust data structure is too large".into()))?;
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: file_size,
            pcwszFilePath: PCWSTR(path.as_ptr()),
            hFile: HANDLE::default(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: data_size,
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: if check_revocation {
                WTD_REVOKE_WHOLECHAIN
            } else {
                WTD_REVOKE_NONE
            },
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 {
                pFile: &raw mut file,
            },
            dwStateAction: WTD_STATEACTION_VERIFY,
            dwProvFlags: if check_revocation {
                WTD_REVOCATION_CHECK_CHAIN
            } else {
                WINTRUST_DATA_PROVIDER_FLAGS::default()
            },
            ..Default::default()
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // SAFETY: structures and path storage remain alive for both calls. Provider
        // state is always closed after verification, including failed verification.
        let (status, signer) = unsafe {
            let status = WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast());
            let signer = signer_subject_from_state(data.hWVTStateData);
            data.dwStateAction = WTD_STATEACTION_CLOSE;
            let _ = WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast());
            (status, signer)
        };
        Ok(NativeTrustResult { status, signer })
    }
}

fn signature_status(status: i32) -> SignatureStatus {
    if status == 0 {
        SignatureStatus::Trusted
    } else if status == TRUST_E_NOSIGNATURE.0 {
        SignatureStatus::Unsigned
    } else {
        SignatureStatus::Untrusted
    }
}

fn revocation_unavailable(status: i32) -> bool {
    status == CRYPT_E_REVOCATION_OFFLINE.0 || status == CERT_E_REVOCATION_FAILURE.0
}

fn native_failure(status: i32) -> NativeTrustFailure {
    NativeTrustFailure {
        status,
        reason: windows::core::Error::from_hresult(HRESULT(status)).to_string(),
    }
}

fn resolve_trust(
    policy: TrustPolicy,
    strict: NativeTrustResult,
    fallback: Option<NativeTrustResult>,
) -> TrustReport {
    if strict.status == 0 {
        return strict.into_report(RevocationStatus::Verified, None);
    }
    let strict_status = strict.status;
    if revocation_unavailable(strict_status)
        && let Some(fallback) = fallback
    {
        if fallback.status != 0 {
            return fallback.into_report(
                RevocationStatus::NotVerified,
                Some(native_failure(strict_status)),
            );
        }
        if policy == TrustPolicy::OfficialNvidiaCatalog
            && fallback
                .signer
                .as_deref()
                .is_some_and(dlss_core::is_nvidia_signer)
        {
            return fallback.into_report(
                RevocationStatus::UnavailableFallback,
                Some(native_failure(strict_status)),
            );
        }
        // Everything but revocation checks out. That is still not trusted,
        // but the user can fix it by going online.
        return TrustReport {
            signature: SignatureStatus::RevocationOffline,
            signer: fallback.signer,
            revocation: RevocationStatus::NotVerified,
            native_failure: Some(native_failure(strict_status)),
        };
    }
    strict.into_report(
        RevocationStatus::NotVerified,
        Some(native_failure(strict_status)),
    )
}

#[expect(
    clippy::undocumented_unsafe_blocks,
    reason = "the function-level safety invariant covers the provider-owned pointer chain"
)]
unsafe fn signer_subject_from_state(state: HANDLE) -> Option<String> {
    // SAFETY: the successful WinVerifyTrust provider state remains open until
    // this function returns.
    let provider = unsafe { WTHelperProvDataFromStateData(state) };
    if provider.is_null() {
        return None;
    }
    let signer = unsafe { WTHelperGetProvSignerFromChain(provider, 0, false, 0) };
    if signer.is_null() {
        return None;
    }
    let certificate = unsafe { WTHelperGetProvCertFromChain(signer, 0) };
    if certificate.is_null() {
        return None;
    }
    let context = unsafe { (*certificate).pCert };
    if context.is_null() {
        return None;
    }
    let length =
        unsafe { CertGetNameStringW(context, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, None) };
    if length <= 1 {
        return None;
    }
    let mut buffer = vec![0_u16; usize::try_from(length).ok()?];
    let written = unsafe {
        CertGetNameStringW(
            context,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            None,
            Some(&mut buffer),
        )
    };
    if written <= 1 {
        return None;
    }
    buffer.truncate(usize::try_from(written - 1).ok()?);
    String::from_utf16(&buffer).ok()
}

pub struct WindowsKnownDirectories;

impl KnownDirectories for WindowsKnownDirectories {
    fn local_app_data(&self) -> Result<PathBuf, CoreError> {
        app_folders::local_app_data()
            .ok_or_else(|| CoreError::Validation("cannot find the local app data folder".into()))
    }

    fn program_data(&self) -> Result<PathBuf, CoreError> {
        app_folders::program_data()
            .ok_or_else(|| CoreError::Validation("cannot find the ProgramData folder".into()))
    }
}

pub struct WindowsAtomicFileReplacer;

impl AtomicFileReplacer for WindowsAtomicFileReplacer {
    fn replace(
        &self,
        target: &Path,
        expected_target_hash: [u8; 32],
        source: &Path,
        expected_source_hash: [u8; 32],
    ) -> Result<(), CoreError> {
        if hash_file(source)? != expected_source_hash {
            return Err(CoreError::Validation("cached source hash changed".into()));
        }
        let stage = target.with_extension(format!(
            "dll.dlss-stage-{}-{:032x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        let result = (|| {
            let mut input = File::open(source)?;
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&stage)?;
            io::copy(&mut input, &mut output)?;
            output.flush()?;
            output.sync_all()?;
            if hash_file(&stage)? != expected_source_hash {
                return Err(CoreError::Validation("staged source hash mismatch".into()));
            }
            // The backup was taken against this hash. Re-read the target as
            // late as possible, so a launcher that rewrote it while the source
            // was being staged fails the swap instead of losing its bytes.
            if hash_file(target)? != expected_target_hash {
                return Err(CoreError::StalePlan);
            }
            let target_wide = wide(target);
            let stage_wide = wide(&stage);
            // SAFETY: both path buffers are NUL-terminated and remain alive for the call.
            unsafe {
                MoveFileExW(
                    PCWSTR(stage_wide.as_ptr()),
                    PCWSTR(target_wide.as_ptr()),
                    MOVE_FILE_FLAGS(MOVEFILE_REPLACE_EXISTING.0 | MOVEFILE_WRITE_THROUGH.0),
                )
                .map_err(|error| replace_error(&error))
            }
        })();
        if stage.exists() {
            let _ = fs::remove_file(stage);
        }
        result
    }
}

pub struct WindowsPrivilegeBroker;

impl PrivilegeBroker for WindowsPrivilegeBroker {
    fn run_elevated(&self, plan: &Path) -> Result<(), CoreError> {
        let executable = std::env::current_exe()?;
        let plan_hash = hex_hash(hash_file(plan)?);
        // The helper looks up this process's account to find its data folder.
        let helper = app_elevation::Command::new(executable)
            .arg("--elevated-helper")
            .arg(plan)
            .arg(plan_hash)
            .arg(std::process::id().to_string())
            .spawn()
            .map_err(elevation_error)?;
        let exit_code = helper.wait().map_err(elevation_error)?;
        // A helper that could not find this account's data folder cannot
        // write a result file there, so it reports through its exit code.
        if exit_code == HELPER_EXIT_OTHER_ACCOUNT {
            return Err(CoreError::Validation(OTHER_ACCOUNT_MESSAGE.into()));
        }
        Ok(())
    }
}

/// Maps a failure to start or wait for the elevated helper, keeping a
/// dismissed UAC prompt apart from a real failure.
fn elevation_error(error: app_elevation::Error) -> CoreError {
    match error {
        app_elevation::Error::Cancelled => CoreError::Cancelled,
        other => CoreError::Validation(format!("could not run the elevated helper: {other}")),
    }
}

pub struct NvidiaSystemTools;

impl NvidiaSystemTools {
    /// Captures the current registry value without interpreting its type.
    ///
    /// # Errors
    /// Returns an error when an existing value cannot be decoded.
    pub fn current_snapshot(&self) -> Result<RegistryValueSnapshot, CoreError> {
        let captured_unix = now_unix();
        let Ok(key) = LOCAL_MACHINE
            .options()
            .read()
            .access(KEY_WOW64_64KEY)
            .open(NGX_KEY)
        else {
            return Ok(RegistryValueSnapshot {
                existed: false,
                registry_view: RegistryView::View64,
                registry_type: None,
                raw: Vec::new(),
                captured_unix,
            });
        };
        match key.get_value(INDICATOR_VALUE) {
            Ok(value) => Ok(RegistryValueSnapshot {
                existed: true,
                registry_view: RegistryView::View64,
                registry_type: Some(u32::from(value.ty())),
                raw: value.to_vec(),
                captured_unix,
            }),
            Err(_) => Ok(RegistryValueSnapshot {
                existed: false,
                registry_view: RegistryView::View64,
                registry_type: None,
                raw: Vec::new(),
                captured_unix,
            }),
        }
    }

    fn writable_key() -> Result<windows_registry::Key, CoreError> {
        LOCAL_MACHINE
            .options()
            .read()
            .write()
            .create()
            .access(KEY_WOW64_64KEY)
            .open(NGX_KEY)
            .map_err(|error| CoreError::Validation(error.to_string()))
    }
}

impl SystemToolProvider for NvidiaSystemTools {
    fn capabilities(&self) -> PlatformCapabilities {
        capabilities()
    }

    fn definitions(&self) -> Vec<SystemToolDefinition> {
        vec![SystemToolDefinition {
            id: SystemToolId(DLSS_INDICATOR_TOOL_ID.into()),
            display_name: "DLSS on-screen indicator".into(),
            warning: "Global setting that affects every compatible game".into(),
            scope: SystemToolScope::Global,
            requires_elevation: true,
        }]
    }

    fn read(&self, id: &SystemToolId) -> Result<SystemToolState, CoreError> {
        ensure_indicator_id(id)?;
        let snapshot = self.current_snapshot()?;
        Ok(snapshot_state(&snapshot))
    }

    fn apply(&self, plan: &ToolChangePlan) -> Result<ToolChangeResult, CoreError> {
        ensure_indicator_id(&plan.tool_id)?;
        if plan.restore_point.is_some() {
            return Err(CoreError::Validation(
                "apply plan unexpectedly contains a restore point".into(),
            ));
        }
        let before = self.current_snapshot()?;
        if snapshot_hash(&before) != plan.expected_current_hash {
            return Err(CoreError::StalePlan);
        }
        let value = match plan.desired {
            SystemToolState::Off => 0,
            SystemToolState::DlssIndicatorDebug => 1,
            SystemToolState::DlssIndicatorProduction => 1024,
            _ => return Err(CoreError::Validation("unsupported indicator state".into())),
        };
        Self::writable_key()?
            .set_u32(INDICATOR_VALUE, value)
            .map_err(|error| CoreError::Validation(error.to_string()))?;
        let after = self.current_snapshot()?;
        let state = snapshot_state(&after);
        Ok(ToolChangeResult {
            tool_id: plan.tool_id.clone(),
            state,
            restore_point: Some(ToolRestorePoint {
                tool_id: plan.tool_id.clone(),
                snapshot: before,
                state_after_hash: snapshot_hash(&after),
                app_version: env!("CARGO_PKG_VERSION").into(),
            }),
        })
    }

    fn restore(
        &self,
        point: &ToolRestorePoint,
        expected_current_hash: [u8; 32],
        allow_stale: bool,
    ) -> Result<ToolChangeResult, CoreError> {
        ensure_indicator_id(&point.tool_id)?;
        // The restore point comes from a plan the helper cannot trust.
        validate_indicator_restore(&point.snapshot)?;
        let current = self.current_snapshot()?;
        if snapshot_hash(&current) != expected_current_hash
            || (!allow_stale && expected_current_hash != point.state_after_hash)
        {
            return Err(CoreError::StalePlan);
        }
        let key = Self::writable_key()?;
        if point.snapshot.existed {
            let registry_type = point
                .snapshot
                .registry_type
                .ok_or_else(|| CoreError::Validation("restore type is missing".into()))?;
            key.set_bytes(
                INDICATOR_VALUE,
                Type::from(registry_type),
                &point.snapshot.raw,
            )
            .map_err(|error| CoreError::Validation(error.to_string()))?;
        } else if key.get_value(INDICATOR_VALUE).is_ok() {
            key.remove_value(INDICATOR_VALUE)
                .map_err(|error| CoreError::Validation(error.to_string()))?;
        }
        let state = snapshot_state(&self.current_snapshot()?);
        Ok(ToolChangeResult {
            tool_id: point.tool_id.clone(),
            state,
            restore_point: None,
        })
    }
}

fn ensure_indicator_id(id: &SystemToolId) -> Result<(), CoreError> {
    if id.0 == DLSS_INDICATOR_TOOL_ID {
        Ok(())
    } else {
        Err(CoreError::Validation("unknown system tool ID".into()))
    }
}

fn snapshot_state(snapshot: &RegistryValueSnapshot) -> SystemToolState {
    if !snapshot.existed {
        return SystemToolState::NotConfigured;
    }
    indicator_state(Some((
        snapshot.registry_type.unwrap_or_default(),
        &snapshot.raw,
    )))
}

#[must_use]
pub fn snapshot_hash(snapshot: &RegistryValueSnapshot) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update([u8::from(snapshot.existed)]);
    hasher.update([match snapshot.registry_view {
        RegistryView::View32 => 32,
        RegistryView::View64 => 64,
    }]);
    match snapshot.registry_type {
        Some(registry_type) => {
            hasher.update([1]);
            hasher.update(registry_type.to_le_bytes());
        }
        None => hasher.update([0]),
    }
    hasher.update(
        u64::try_from(snapshot.raw.len())
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    hasher.update(&snapshot.raw);
    hasher.finalize().into()
}

/// The exit code of an elevated helper that runs as another account than the
/// app that started it and could not find the app's data folder.
pub const HELPER_EXIT_OTHER_ACCOUNT: u32 = 3;
/// The exit code of an elevated helper that stopped before it could write a
/// result file for any other reason.
pub const HELPER_EXIT_FAILED: u32 = 2;

const OTHER_ACCOUNT_MESSAGE: &str = "Windows ran the administrator step as another account, and \
     DLSS Updater could not find your data folder from that account. Sign in to Windows with an \
     administrator account, then try again.";

/// Why the elevated helper stopped before it could write a result file.
#[derive(Debug)]
pub enum HelperFailure {
    /// The helper runs as another account, and it could not find the data
    /// folder of the account that started it.
    OtherAccount,
    Failed(CoreError),
}

impl HelperFailure {
    #[must_use]
    pub const fn exit_code(&self) -> u32 {
        match self {
            Self::OtherAccount => HELPER_EXIT_OTHER_ACCOUNT,
            Self::Failed(_) => HELPER_EXIT_FAILED,
        }
    }
}

impl From<CoreError> for HelperFailure {
    fn from(error: CoreError) -> Self {
        Self::Failed(error)
    }
}

impl From<io::Error> for HelperFailure {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl std::fmt::Display for HelperFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OtherAccount => f.write_str(OTHER_ACCOUNT_MESSAGE),
            Self::Failed(error) => error.fmt(f),
        }
    }
}

/// Elevated entry point. The caller supplies only a plan file; registry paths
/// are resolved above from the allowlisted tool ID.
///
/// The data folder is the one of the account that runs `launcher_pid`, which
/// must be this same executable. With over-the-shoulder elevation, a standard
/// user approves the prompt with an administrator's password, and the helper
/// runs as that administrator. Its own `%LOCALAPPDATA%` is then not the one
/// the app wrote the plan to.
///
/// # Errors
/// Returns an error when helper paths, the serialized plan, independent plan
/// validation, execution, or result persistence fails.
pub fn run_elevated_helper(
    plan_path: &Path,
    expected_plan_hash: [u8; 32],
    launcher_pid: u32,
) -> Result<(), HelperFailure> {
    tracing::info!(plan = %plan_path.display(), launcher_pid, "elevated helper started");
    let (local, from_launcher) = match launcher_local_app_data(launcher_pid) {
        Ok(local) => (local, true),
        Err(error) => {
            tracing::warn!(%error, "could not find the data folder of the account that started the helper");
            (WindowsKnownDirectories.local_app_data()?, false)
        }
    };
    let base = local.join(crate::DATA_FOLDER);
    let plan_directory = base.join("helper-plans");
    let result_directory = base.join("helper-results");
    fs::create_dir_all(&plan_directory)?;
    fs::create_dir_all(&result_directory)?;
    let canonical_plan = plan_path.canonicalize()?;
    let canonical_plan_directory = plan_directory.canonicalize()?;
    if canonical_plan.parent() != Some(canonical_plan_directory.as_path()) {
        if !from_launcher {
            return Err(HelperFailure::OtherAccount);
        }
        return Err(CoreError::Validation(
            "helper plan is outside the private plan directory".into(),
        )
        .into());
    }
    let plan_bytes = fs::read(&canonical_plan)?;
    if <[u8; 32]>::from(Sha256::digest(&plan_bytes)) != expected_plan_hash {
        return Err(CoreError::Validation("elevated helper plan digest mismatch".into()).into());
    }
    let plan: ElevatedHelperPlan = read_versioned_json_bytes(&plan_bytes, 1)?;
    let result = match plan {
        ElevatedHelperPlan::SystemTool(plan) => {
            // Validate the result path before doing anything else so that any
            // subsequent failure can be reported back to the caller through the
            // result file rather than vanishing into a headless process.
            validate_helper_paths(&plan.nonce, &plan.result_path, &result_directory)?;
            let outcome: Result<ToolChangeResult, String> = (|| {
                ensure_indicator_id(&plan.tool_id).map_err(|error| error.to_string())?;
                if let Some(point) = &plan.restore_point {
                    if point.tool_id != plan.tool_id {
                        return Err("restore tool ID mismatch".into());
                    }
                    NvidiaSystemTools
                        .restore(point, plan.expected_current_hash, plan.allow_stale_restore)
                        .map_err(|error| error.to_string())
                } else {
                    NvidiaSystemTools
                        .apply(&plan)
                        .map_err(|error| error.to_string())
                }
            })();
            write_versioned_json(&plan.result_path, 1, &outcome)
        }
        ElevatedHelperPlan::FileSwap(plan) => {
            validate_helper_paths(&plan.nonce, &plan.result_path, &result_directory)?;
            let outcome: Result<BatchResult, String> = (|| {
                if plan.operation.nonce != plan.nonce {
                    return Err("file plan nonce mismatch".into());
                }
                let staged = validate_file_plan(&plan, &base).map_err(|error| error.to_string())?;
                Ok(execute_plan(
                    &staged.operation,
                    &WindowsDllInspector,
                    &WindowsAtomicFileReplacer,
                    &BackupStore::new(base.join("backups")),
                    now_unix(),
                ))
            })();
            write_versioned_json(&plan.result_path, 1, &outcome)
        }
    };
    match &result {
        Ok(()) => tracing::info!("elevated helper completed"),
        Err(error) => tracing::error!(%error, "elevated helper failed"),
    }
    Ok(result?)
}

/// The `%LOCALAPPDATA%` of the account that runs `pid`, which must be this
/// same executable.
///
/// The process and its token are opened for query only. When Windows refuses
/// either, the helper stops: it never widens its own rights to look.
fn launcher_local_app_data(pid: u32) -> Result<PathBuf, CoreError> {
    // SAFETY: `OpenProcess` takes no pointers; the handle it returns is owned
    // from here on.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map(owned)
        .map_err(|error| windows_error(&error))?;
    let image = process_image(&process)?;
    let own = std::env::current_exe()?.canonicalize()?;
    if image.canonicalize()? != own {
        return Err(CoreError::Validation(
            "the process that started the helper is not this app".into(),
        ));
    }
    let mut token = HANDLE::default();
    // SAFETY: `process` is a live handle, and `token` receives a handle that
    // is owned from here on.
    unsafe {
        OpenProcessToken(
            borrowed(&process),
            TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
            &raw mut token,
        )
    }
    .map_err(|error| windows_error(&error))?;
    let token = owned(token);
    // SAFETY: the folder ID is a constant, and `token` is a live token handle
    // opened with the query and impersonate rights the call requires.
    let raw = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_DEFAULT,
            Some(borrowed(&token)),
        )
    }
    .map_err(|error| windows_error(&error))?;
    // SAFETY: a successful call returns a NUL-terminated string that this
    // function owns until it is freed below.
    let path = OsString::from_wide(unsafe { raw.as_wide() });
    // SAFETY: the string was copied above and is freed exactly once.
    unsafe { CoTaskMemFree(Some(raw.0.cast_const().cast())) };
    tracing::info!(path = %Path::new(&path).display(), "using the data folder of the account that started the helper");
    Ok(PathBuf::from(path))
}

fn process_image(process: &OwnedHandle) -> Result<PathBuf, CoreError> {
    let mut buffer = vec![0_u16; 32_768];
    let mut length = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
    // SAFETY: `buffer` holds `length` units and outlives the call, which
    // writes the path's length back to `length`.
    unsafe {
        QueryFullProcessImageNameW(
            borrowed(process),
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &raw mut length,
        )
    }
    .map_err(|error| windows_error(&error))?;
    buffer.truncate(usize::try_from(length).unwrap_or_default());
    Ok(PathBuf::from(OsString::from_wide(&buffer)))
}

fn validate_helper_paths(
    nonce: &str,
    result_path: &Path,
    result_directory: &Path,
) -> Result<(), CoreError> {
    if nonce.len() < 16
        || nonce.len() > 128
        || !nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(CoreError::Validation("invalid helper nonce".into()));
    }
    if result_path != result_directory.join(format!("{nonce}.json")) {
        return Err(CoreError::Validation("invalid helper result path".into()));
    }
    Ok(())
}

struct StagedFilePlan {
    operation: OperationPlan,
    sources: Vec<PathBuf>,
}

impl Drop for StagedFilePlan {
    fn drop(&mut self) {
        for source in &self.sources {
            if let Err(error) = fs::remove_file(source)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(path = %source.display(), %error, "could not remove elevated source staging file");
            }
        }
    }
}

fn validate_file_plan(plan: &ElevatedFilePlan, base: &Path) -> Result<StagedFilePlan, CoreError> {
    let game_root = plan.game_root.canonicalize()?;
    // Store enumeration alone proves the plan's game exists at the declared
    // root; the DLLs under it are validated individually below.
    let discovered_game = WindowsGameLocator.locate().0.into_iter().find(|game| {
        game.id == plan.game_id && game.root.canonicalize().ok() == Some(game_root.clone())
    });
    // A manual game must be a folder the user added in the app, not any
    // folder a plan names.
    let manual_game = (plan.game_id.0.starts_with("manual:") && is_custom_root(base, &game_root)?)
        .then(|| crate::manual_install(&game_root))
        .transpose()?
        .filter(|game| game.id == plan.game_id);
    if discovered_game.is_none() && manual_game.is_none() {
        return Err(CoreError::Validation(
            "file plan does not belong to the declared game".into(),
        ));
    }
    // Enumerate the game's managed DLLs without inspecting them: only the
    // handful of targets named by the plan need their contents proven, and
    // each one is inspected individually below.
    let installations = crate::managed_dll_entries(&plan.game_id, &game_root)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    let stores = HelperStores::resolve(base);
    // Owns every staged copy from the moment it exists: an item that fails
    // validation further down returns early, and dropping this removes the
    // copies staged for the items before it.
    let mut staged_plan = StagedFilePlan {
        operation: OperationPlan {
            nonce: plan.operation.nonce.clone(),
            swaps: Vec::with_capacity(plan.operation.swaps.len()),
        },
        sources: Vec::with_capacity(plan.operation.swaps.len()),
    };
    for (index, swap) in plan.operation.swaps.iter().enumerate() {
        if swap.game != plan.game_id {
            return Err(CoreError::Validation("file plan game ID mismatch".into()));
        }
        let target = swap.target_path.canonicalize()?;
        if !target.starts_with(&game_root) {
            return Err(CoreError::Validation(
                "target is outside the game root".into(),
            ));
        }
        if target
            .file_name()
            .and_then(dlss_core::DllKind::classify)
            .is_none()
        {
            return Err(CoreError::Validation(
                "target is not a managed NVIDIA DLL".into(),
            ));
        }
        let (_, installation_path) = installations
            .iter()
            .find(|(id, _)| *id == swap.installation)
            .ok_or_else(|| {
                CoreError::Validation("target is not a discovered DLL installation".into())
            })?;
        if installation_path.canonicalize()? != target
            || WindowsDllInspector.inspect_structure(&target)?.sha256 != swap.expected_sha256
        {
            return Err(CoreError::Validation(
                "target does not match the discovered DLL installation".into(),
            ));
        }
        let source = swap.source_path.canonicalize()?;
        let kind = identify_helper_source(&stores, &source, swap.source_sha256, &target)?;
        if hash_file(&source)? != swap.source_sha256 {
            return Err(CoreError::Validation(
                "source does not match its recorded hash".into(),
            ));
        }
        validate_helper_source(&source, kind, &target)?;
        let staged = stage_elevated_source(
            &source,
            &target,
            swap.source_sha256,
            &plan.nonce,
            index,
            kind,
        )?;
        staged_plan.sources.push(staged.clone());
        let mut staged_swap: PlannedSwap = swap.clone();
        staged_swap.target_path = target;
        staged_swap.source_path = staged;
        staged_plan.operation.swaps.push(staged_swap);
    }
    Ok(staged_plan)
}

/// Checks a source's contents the way its store requires.
///
/// - A release DLL needs an NVIDIA signature, and may use the offline
///   revocation fallback the release cache uses.
/// - An import needs an NVIDIA signature with a completed revocation check,
///   and version strings that identify it as the target's DLL.
/// - A backup is what the game had, which need not be signed by NVIDIA. It is
///   checked as an x86-64 DLL only, because `identify_helper_source` allows
///   it only at its own original path.
fn validate_helper_source(path: &Path, kind: HelperSource, target: &Path) -> Result<(), CoreError> {
    match kind {
        HelperSource::Release => validate_nvidia_dll(path, TrustPolicy::OfficialNvidiaCatalog),
        HelperSource::Import => {
            validate_nvidia_dll(path, TrustPolicy::Strict)?;
            check_dll_identity(
                &WindowsDllInspector,
                path,
                target.file_name().unwrap_or_default(),
            )
        }
        HelperSource::Backup => {
            if !WindowsDllInspector.inspect_structure(path)?.x86_64 {
                return Err(CoreError::Validation("backup is not an x86-64 DLL".into()));
            }
            let trust = WindowsTrustVerifier.verify(path, TrustPolicy::OfficialNvidiaCatalog);
            if let Some(problem) = trust.as_ref().ok().and_then(nvidia_trust_problem) {
                tracing::warn!(path = %path.display(), problem, "restoring a backup that is not signed by NVIDIA to its original path");
            }
            Ok(())
        }
    }
}

fn validate_nvidia_dll(path: &Path, policy: TrustPolicy) -> Result<(), CoreError> {
    // Structure only: the trust verdict that matters here is the explicit
    // policy-aware verification on the next line, not the strict-policy one an
    // `inspect` would additionally compute and discard.
    let metadata = WindowsDllInspector.inspect_structure(path)?;
    if !metadata.x86_64 || metadata.version.is_none() {
        return Err(CoreError::Validation(
            "source is not an x86-64 DLL with a version resource".into(),
        ));
    }
    let trust = WindowsTrustVerifier.verify(path, policy)?;
    if let Some(problem) = nvidia_trust_problem(&trust) {
        return Err(CoreError::Validation(format!(
            "source failed elevated NVIDIA trust validation: {problem}"
        )));
    }
    Ok(())
}

fn stage_elevated_source(
    source: &Path,
    target: &Path,
    expected_hash: [u8; 32],
    nonce: &str,
    index: usize,
    kind: HelperSource,
) -> Result<PathBuf, CoreError> {
    let parent = target
        .parent()
        .ok_or_else(|| CoreError::Validation("target has no parent directory".into()))?;
    let staged = parent.join(format!(".dlss-source-{nonce}-{index}.dll"));
    let result = (|| {
        let mut input = File::open(source)?;
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)?;
        io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        drop(output);
        if hash_file(&staged)? != expected_hash {
            return Err(CoreError::Validation(
                "elevated source staging hash mismatch".into(),
            ));
        }
        validate_helper_source(&staged, kind, target)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    #[test]
    fn replacer_swaps_a_target_that_still_matches_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nvngx_dlss.dll");
        let source = dir.path().join("source.dll");
        fs::write(&target, b"old").unwrap();
        fs::write(&source, b"new").unwrap();
        WindowsAtomicFileReplacer
            .replace(&target, sha(b"old"), &source, sha(b"new"))
            .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        // Nothing staged is left beside the target.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn replacer_refuses_a_target_that_changed_since_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nvngx_dlss.dll");
        let source = dir.path().join("source.dll");
        fs::write(&target, b"rewritten by a launcher").unwrap();
        fs::write(&source, b"new").unwrap();
        let result = WindowsAtomicFileReplacer.replace(&target, sha(b"old"), &source, sha(b"new"));
        assert!(matches!(result, Err(CoreError::StalePlan)));
        assert_eq!(fs::read(&target).unwrap(), b"rewritten by a launcher");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    fn native(status: i32, signer: Option<&str>) -> NativeTrustResult {
        NativeTrustResult {
            status,
            signer: signer.map(str::to_owned),
        }
    }

    #[test]
    fn strict_trust_requires_revocation_success() {
        let report = resolve_trust(
            TrustPolicy::Strict,
            native(0, Some("NVIDIA Corporation")),
            None,
        );
        assert_eq!(report.signature, SignatureStatus::Trusted);
        assert_eq!(report.revocation, RevocationStatus::Verified);
    }

    #[test]
    fn only_offline_revocation_for_official_nvidia_can_fallback() {
        let offline = CRYPT_E_REVOCATION_OFFLINE.0;
        let accepted = resolve_trust(
            TrustPolicy::OfficialNvidiaCatalog,
            native(offline, None),
            Some(native(0, Some("NVIDIA Corporation"))),
        );
        assert_eq!(accepted.signature, SignatureStatus::Trusted);
        assert_eq!(accepted.revocation, RevocationStatus::UnavailableFallback);
        assert_eq!(accepted.native_failure.unwrap().status, offline);

        let wrong_signer = resolve_trust(
            TrustPolicy::OfficialNvidiaCatalog,
            native(offline, None),
            Some(native(0, Some("Example Publisher"))),
        );
        assert_ne!(
            wrong_signer.revocation,
            RevocationStatus::UnavailableFallback
        );

        let strict = resolve_trust(
            TrustPolicy::Strict,
            native(offline, None),
            Some(native(0, Some("NVIDIA Corporation"))),
        );
        assert_eq!(strict.signature, SignatureStatus::RevocationOffline);
        assert_eq!(strict.revocation, RevocationStatus::NotVerified);
    }

    #[test]
    fn offline_is_reported_only_when_the_rest_of_the_signature_checks_out() {
        let offline = CRYPT_E_REVOCATION_OFFLINE.0;
        let bad_digest = 0x8009_6010_u32.cast_signed();
        for policy in [TrustPolicy::Strict, TrustPolicy::OfficialNvidiaCatalog] {
            let broken = resolve_trust(
                policy,
                native(offline, None),
                Some(native(bad_digest, Some("NVIDIA Corporation"))),
            );
            assert_eq!(broken.signature, SignatureStatus::Untrusted);
            let other_publisher = resolve_trust(
                policy,
                native(offline, None),
                Some(native(0, Some("Example Publisher"))),
            );
            assert_eq!(
                other_publisher.signature,
                SignatureStatus::RevocationOffline
            );
            assert!(nvidia_trust_problem(&other_publisher).is_some());
        }
    }

    #[test]
    fn non_revocation_trust_failures_never_fallback() {
        for status in [
            0x8009_6010_u32.cast_signed(), // TRUST_E_BAD_DIGEST
            0x800B_0101_u32.cast_signed(), // CERT_E_EXPIRED
            0x800B_0109_u32.cast_signed(), // CERT_E_UNTRUSTEDROOT
            0x800B_0111_u32.cast_signed(), // TRUST_E_EXPLICIT_DISTRUST
        ] {
            let report = resolve_trust(
                TrustPolicy::OfficialNvidiaCatalog,
                native(status, Some("NVIDIA Corporation")),
                Some(native(0, Some("NVIDIA Corporation"))),
            );
            assert_eq!(report.signature, SignatureStatus::Untrusted);
            assert_eq!(report.revocation, RevocationStatus::NotVerified);
            assert_eq!(report.native_failure.unwrap().status, status);
        }
    }

    #[test]
    fn elevated_helper_rejects_bad_nonces_and_result_paths() {
        let results = PathBuf::from(r"C:\private\helper-results");
        assert!(validate_helper_paths("short", Path::new("x"), &results).is_err());
        assert!(
            validate_helper_paths(
                "0123456789abcdef",
                Path::new(r"C:\elsewhere\0123456789abcdef.json"),
                &results,
            )
            .is_err()
        );
        assert!(
            validate_helper_paths(
                "0123456789abcdef",
                &results.join("0123456789abcdef.json"),
                &results,
            )
            .is_ok()
        );
    }
}
