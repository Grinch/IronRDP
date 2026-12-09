use core::cell::{Cell, RefCell, UnsafeCell};
use core::ffi::c_void;
use core::hash::{Hash as _, Hasher as _};
use core::ptr::with_exposed_provenance;
use core::time::Duration;
use std::collections::{HashMap, HashSet};
use std::hash::DefaultHasher;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, FormatDataRequest,
    FormatDataResponse,
};
use tracing::{debug, error, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, S_OK, WPARAM};
use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage, IDataObject};
use windows::Win32::System::DataExchange::{
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, RemoveClipboardFormatListener,
};
use windows::Win32::System::Ole::{OleGetClipboard, OleSetClipboard, OleUninitialize};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    KillTimer, SetTimer, WM_CLIPBOARDUPDATE, WM_NCDESTROY, WM_RENDERALLFORMATS, WM_RENDERFORMAT, WM_TIMER,
};
use windows::core::{HRESULT, Interface as _};

use crate::windows::clipboard_data_ref::ClipboardDataRef;
use crate::windows::data_object::{FileFormatIds, RemoteDataObject};
use crate::windows::file_list::{
    build_local_file_list, decode_file_group_descriptor, fits_without_huge_file_support, image_formats_beside_files,
    is_file_list_format, is_portable_format, is_sendable_descriptor, omit_synthesized_dibv5,
};
use crate::windows::local_files::{LocalFileSource, LocalFiles, VirtualFiles, hglobal_data};
use crate::windows::os_clipboard::OwnedOsClipboard;
use crate::windows::remote_format_registry::{RemoteClipboardFormatRegistry, register_format_name};
use crate::windows::shared::ClipboardShared;
use crate::windows::transport::RemoteTransport;
use crate::windows::upload_watch::UploadWatch;
use crate::windows::utils::render_format;
use crate::windows::{
    BackendEvent, WM_CLIPRDR_ANNOUNCE, WM_CLIPRDR_BACKEND_EVENT, WM_CLIPRDR_RELEASE, WinCliprdrError, WinCliprdrResult,
};

const IDT_CLIPBOARD_RETRY: usize = 1;
/// Checks whether a local clipboard change held back for a download can go out yet.
const IDT_CLIPBOARD_HELD: usize = 2;
const HELD_UPDATE_CHECK_MS: u32 = 500;
/// Checks whether the remote gave up on files it was reading from here.
const IDT_UPLOAD_CHECK: usize = 3;
const UPLOAD_CHECK_MS: u32 = 1_000;
/// Waits for a burst of local clipboard changes to end before reading the clipboard.
const IDT_CLIPBOARD_SETTLE: usize = 4;
/// Applications often write the clipboard in several `OpenClipboard` sessions a few milliseconds
/// apart, such as an image and then the file it was saved to: the clipboard is read once nothing
/// has changed for this long.
const SETTLE_QUIET: Duration = Duration::from_millis(30);
/// The longest a burst is waited out, counted from its first change, so that a writer that never
/// pauses is still announced.
const SETTLE_CAP: Duration = Duration::from_millis(250);
/// Clipboard managers and history skip content that carries this format; password managers set
/// it on what they copy.
const EXCLUDE_FROM_MONITORS_FORMAT: &str = "ExcludeClipboardContentFromMonitorProcessing";
/// Clipboard managers put back what they read right after it changed. A change this soon after
/// the remote's data reached the clipboard (was put there, or fetched by an application) that
/// holds the same data is that, not a copy (see [`WinClipboardImpl::looks_like_remote_rewrite`]).
const REWRITE_WINDOW: Duration = Duration::from_secs(1);
/// Remote data larger than this is not remembered, so a rewrite of it is announced.
const FINGERPRINT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Files found on the local clipboard, before they are turned into a [`LocalFileSource`].
enum LocalClipboardFiles {
    Paths(Vec<PathBuf>),
    /// `FileGroupDescriptorW` and `FileContents` from another application.
    Virtual,
}

/// What the remote last offered, kept to tell its data from a copy when it comes back from
/// another application that rewrote the clipboard.
struct RemoteOffer {
    /// The offered formats as local ids, as [`rewrite_format_set`] lists them.
    formats: HashSet<ClipboardFormatId>,
    /// What the remote sent for `CF_UNICODETEXT` and `CF_DIB`, once fetched.
    data: HashMap<ClipboardFormatId, DataFingerprint>,
    /// When the offer was put on the clipboard, or data for it last fetched.
    at: Instant,
}

/// The data of a clipboard format, boiled down to compare it with what another application wrote.
#[derive(Clone, Copy)]
struct DataFingerprint {
    len: usize,
    hash: u64,
}

impl DataFingerprint {
    /// `None` for formats other than `CF_UNICODETEXT` and `CF_DIB`, and for data too large to
    /// be worth hashing.
    fn of(format: ClipboardFormatId, data: &[u8]) -> Option<Self> {
        if data.len() > FINGERPRINT_MAX_BYTES {
            return None;
        }

        let significant = significant_data(format, data)?;
        Some(Self {
            len: significant.len(),
            hash: hash_bytes(significant),
        })
    }

    fn matches(&self, format: ClipboardFormatId, data: &[u8]) -> bool {
        significant_data(format, data)
            .is_some_and(|significant| significant.len() == self.len && hash_bytes(significant) == self.hash)
    }
}

/// The part of `data` that is the value of `format`: text ends at its null terminator, and a
/// bitmap is cut after its last nonzero byte, as a global memory block may be rounded up in size
/// and a writer may leave its terminator out.
fn significant_data(format: ClipboardFormatId, data: &[u8]) -> Option<&[u8]> {
    let end = match format {
        ClipboardFormatId::CF_UNICODETEXT => data
            .chunks_exact(2)
            .take_while(|unit| *unit != [0, 0])
            .count()
            .checked_mul(2)?,
        ClipboardFormatId::CF_DIB => data
            .iter()
            .rposition(|byte| *byte != 0)
            .map_or(0, |last| last.saturating_add(1)),
        _ => return None,
    };

    data.get(..end)
}

fn hash_bytes(data: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

/// Internal implementation of the clipboard processing logic.
pub(crate) struct WinClipboardImpl {
    window: HWND,
    transport: Rc<RemoteTransport>,
    file_transfer: bool,
    /// OLE was initialized on this thread for this clipboard, and is uninitialized on teardown.
    ole_available: bool,
    /// Local ids of the formats used for files; `None` if they couldn't be registered.
    file_format_ids: Option<FileFormatIds>,
    // Number of attempts spent to process current clipboard message
    attempt: u32,
    // Message to retry
    retry_message: Option<BackendEvent>,
    // Formats available on the remote (represented as LOCAL format ids)
    available_formats_on_remote: Vec<ClipboardFormatId>,
    remote_format_registry: RemoteClipboardFormatRegistry,
    /// `Cliprdr` reached the Ready state, which `initiate_file_copy` requires.
    channel_ready: bool,
    local_files: LocalFiles,
    /// Data object put on the clipboard for remote files.
    remote_data_object: Option<IDataObject>,
    /// Keeps the multithreaded apartment, where remote file streams live, while OLE is in use.
    mta_usage: Option<CO_MTA_USAGE_COOKIE>,
    /// A local clipboard change is waiting for a download from the remote to finish.
    held_update: bool,
    upload_watch: UploadWatch,
    upload_check_running: bool,
    /// The remote's last copy, if it went on the clipboard as formats of its own (not files).
    remote_offer: Option<RemoteOffer>,
}

impl WinClipboardImpl {
    pub(crate) fn new(
        window: HWND,
        shared: Arc<ClipboardShared>,
        backend_rx: mpsc::Receiver<BackendEvent>,
        file_transfer: bool,
        ole_available: bool,
    ) -> Self {
        let file_format_ids = file_format_ids();

        let mta_usage = if ole_available {
            // SAFETY: Plain call; balanced by `CoDecrementMTAUsage` in `shutdown`.
            match unsafe { CoIncrementMTAUsage() } {
                Ok(cookie) => Some(cookie),
                Err(error) => {
                    warn!(%error, "Failed to initialize the multithreaded apartment");
                    None
                }
            }
        } else {
            None
        };

        Self {
            window,
            transport: Rc::new(RemoteTransport::new(shared, backend_rx)),
            file_transfer,
            ole_available,
            file_format_ids,
            attempt: 0,
            retry_message: None,
            available_formats_on_remote: Vec::new(),
            remote_format_registry: Default::default(),
            channel_ready: false,
            local_files: LocalFiles::default(),
            remote_data_object: None,
            mta_usage,
            held_update: false,
            upload_watch: UploadWatch::default(),
            upload_check_running: false,
            remote_offer: None,
        }
    }

    /// Whether local files can be offered to the remote.
    fn can_send_files(&self) -> bool {
        self.file_transfer_negotiated() && self.channel_ready
    }

    /// Whether remote files can be put on the local clipboard.
    fn can_receive_files(&self) -> bool {
        self.file_transfer_negotiated() && self.ole_available
    }

    /// Whether file transfer is enabled here and was negotiated with the remote.
    fn file_transfer_negotiated(&self) -> bool {
        self.file_transfer
            && self
                .transport
                .shared()
                .capabilities()
                .contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED)
    }

    /// Whether the clipboard holds what this instance put there for the remote.
    fn owns_clipboard(&self) -> bool {
        // SAFETY: `GetClipboardOwner` is always safe to call.
        let owner = unsafe { GetClipboardOwner() };
        owner == Ok(self.window) || self.owns_ole_clipboard()
    }

    fn owns_ole_clipboard(&self) -> bool {
        self.remote_data_object.as_ref().is_some_and(is_current_ole_clipboard)
    }

    /// Whether the clipboard, which no longer holds the remote's data, holds that data put back by
    /// another application: clipboard managers rewrite what they read, and announcing it would
    /// send the remote's own copy back to it, where a manager of its own can do the same again.
    ///
    /// It is only taken for the remote's data when all of these hold, and any doubt means no:
    /// - the remote's last copy was formats of its own (not files), and the change came within
    ///   [`REWRITE_WINDOW`] of the data reaching the clipboard, `changed_at` being the first change
    ///   of the burst;
    /// - the clipboard's formats, filtered as an announcement's are, are the ones the remote offered;
    /// - it holds text or a bitmap, and every such format has the data the remote sent for it.
    fn looks_like_remote_rewrite(&self, changed_at: Instant) -> bool {
        let Some(offer) = &self.remote_offer else {
            return false;
        };

        if changed_at.saturating_duration_since(offer.at) > REWRITE_WINDOW {
            return false;
        }

        // Left open for a moment by the writer, perhaps: announcing then is the safe side.
        let Ok(mut clipboard) = OwnedOsClipboard::new(self.window) else {
            return false;
        };
        let Ok(mut formats) = clipboard.enum_available_formats() else {
            return false;
        };
        formats.retain(is_portable_format);
        let local_formats = rewrite_format_set(formats.iter().map(|format| format.id()).collect());
        if local_formats.is_empty() || local_formats != offer.formats {
            return false;
        }

        let mut compared = false;
        for format in [ClipboardFormatId::CF_UNICODETEXT, ClipboardFormatId::CF_DIB] {
            if !local_formats.contains(&format) {
                continue;
            }

            let matches = offer.data.get(&format).is_some_and(|fingerprint| {
                ClipboardDataRef::get(&clipboard, format).is_some_and(|data| fingerprint.matches(format, data.data()))
            });
            if !matches {
                return false;
            }
            compared = true;
        }

        compared
    }

    fn on_format_data_request(&mut self, request: &FormatDataRequest) -> WinCliprdrResult<Option<ClipboardMessage>> {
        // Get data from the clipboard and send event to the main event loop
        let clipboard = OwnedOsClipboard::new(self.window)?;

        let buffer = ClipboardDataRef::get(&clipboard, request.format).map(|borrowed| borrowed.data().to_vec());

        let response = match buffer {
            Some(data) => FormatDataResponse::new_data(data),
            None => {
                // No data available for this format
                FormatDataResponse::new_error()
            }
        };

        Ok(Some(ClipboardMessage::SendFormatData(response)))
    }

    fn on_format_data_response(
        &mut self,
        requested_local_format: ClipboardFormatId,
        response: &FormatDataResponse<'_>,
    ) -> WinCliprdrResult<()> {
        if response.is_error() {
            // No data available for this format anymore
            return Ok(());
        }

        // SAFETY: `on_format_data_response` is only called in a context of processing
        // `WM_RENDERFORMAT` and `WM_RENDERALLFORMATS` messages, or with the clipboard opened by its
        // owner, so we can safely assume that calling `ClipboardData::render` is safe.
        unsafe {
            render_format(requested_local_format, response.data())?;
        }

        if let Some(offer) = &mut self.remote_offer {
            offer.at = Instant::now();
            if let Some(fingerprint) = DataFingerprint::of(requested_local_format, response.data()) {
                offer.data.insert(requested_local_format, fingerprint);
            }
        }

        Ok(())
    }

    fn on_clipboard_update(&mut self) -> WinCliprdrResult<Option<ClipboardMessage>> {
        if self.owns_clipboard() {
            // The clipboard holds remote data (e.g. while reconnecting): it can't be offered back.
            self.local_files.offer(None);
            return Ok(Some(ClipboardMessage::SendInitiateCopy(Vec::new())));
        }

        let mut clipboard = OwnedOsClipboard::new(self.window)?;
        let formats = clipboard.enum_available_formats()?;

        let files = if self.can_send_files() {
            self.find_local_files(&mut clipboard, &formats)
        } else {
            None
        };
        drop(clipboard);

        if let Some(source) = files.and_then(|files| self.local_file_source(files)) {
            let descriptors = source.descriptors();
            self.local_files.offer(Some(Rc::new(source)));
            // An image saved to a file is on the clipboard as a picture too: offer both.
            let image_formats = image_formats_beside_files(&formats);
            debug!(
                file_count = descriptors.len(),
                formats = ?format_names(&image_formats),
                "Announced local files to the remote"
            );
            if image_formats.is_empty() {
                return Ok(Some(ClipboardMessage::SendInitiateFileCopy(descriptors)));
            }
            return Ok(Some(ClipboardMessage::SendInitiateFileCopyWithFormats {
                files: descriptors,
                formats: image_formats,
            }));
        }

        self.local_files.offer(None);

        let mut formats = formats;
        formats.retain(is_portable_format);
        omit_synthesized_dibv5(&mut formats);

        let mut filtered_format_ids = formats.iter().map(|f| f.id()).collect::<HashSet<_, _>>();
        filter_format_ids(&mut filtered_format_ids);
        formats.retain(|format| filtered_format_ids.contains(&format.id()));

        debug!(file_count = 0, formats = ?format_names(&formats), "Announced local clipboard formats to the remote");

        Ok(Some(ClipboardMessage::SendInitiateCopy(formats)))
    }

    /// Looks for files on the open clipboard: `CF_HDROP` paths first, then descriptors of
    /// files provided by another application through `FileContents`.
    fn find_local_files(
        &self,
        clipboard: &mut OwnedOsClipboard,
        formats: &[ClipboardFormat],
    ) -> Option<LocalClipboardFiles> {
        let has_format = |id: ClipboardFormatId| formats.iter().any(|format| format.id() == id);

        if has_format(ClipboardFormatId::CF_HDROP) {
            if let Some(paths) = clipboard.dropped_files() {
                return Some(LocalClipboardFiles::Paths(paths));
            }
        }

        let ids = self.file_format_ids?;
        let file_descriptor = ClipboardFormatId::new(u32::from(ids.file_descriptor));
        let file_contents = ClipboardFormatId::new(u32::from(ids.file_contents));

        if self.ole_available && has_format(file_descriptor) && has_format(file_contents) {
            return Some(LocalClipboardFiles::Virtual);
        }

        None
    }

    fn local_file_source(&self, files: LocalClipboardFiles) -> Option<LocalFileSource> {
        // Without it, the remote can't read past 4 GiB: larger files are left out of the offer.
        let huge_files = self
            .transport
            .shared()
            .capabilities()
            .contains(ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED);

        match files {
            LocalClipboardFiles::Paths(paths) => {
                let mut entries = build_local_file_list(&paths);
                if !huge_files {
                    entries.retain(|entry| fits_without_huge_file_support(&entry.descriptor));
                }
                if entries.is_empty() {
                    return None;
                }
                Some(LocalFileSource::Paths(entries))
            }
            LocalClipboardFiles::Virtual => {
                let ids = self.file_format_ids?;

                // SAFETY: OLE was initialized on this thread (`ole_available`).
                let data_object = match unsafe { OleGetClipboard() } {
                    Ok(data_object) => data_object,
                    Err(error) => {
                        debug!(%error, "Failed to get the local clipboard data object");
                        return None;
                    }
                };

                // The list comes from the object that provides the contents, so the two match
                // even if the clipboard changes meanwhile.
                let descriptors = hglobal_data(&data_object, ids.file_descriptor)
                    .and_then(|data| decode_file_group_descriptor(&data))?;

                let files = descriptors
                    .into_iter()
                    .zip(0i32..)
                    .filter(|(descriptor, _)| is_sendable_descriptor(descriptor))
                    .filter(|(descriptor, _)| huge_files || fits_without_huge_file_support(descriptor))
                    .collect::<Vec<_>>();
                if files.is_empty() {
                    return None;
                }

                Some(LocalFileSource::Virtual(VirtualFiles::new(
                    data_object,
                    ids.file_contents,
                    files,
                )))
            }
        }
    }

    fn get_remote_format_data(
        &mut self,
        format: ClipboardFormatId,
    ) -> WinCliprdrResult<Option<FormatDataResponse<'static>>> {
        let mapped_format = self.remote_format_registry.local_to_remote(format);

        let remote_format = if let Some(format) = mapped_format {
            format
        } else {
            // Format is unknown or not supported on the local machine
            return Ok(None);
        };

        // We need to receive data from the remote clipboard immediately, because Windows
        // expects us to set clipboard data before returning from `WM_RENDERFORMAT` handler.
        //
        // Sadly, this will block the GUI thread, while data is being received
        self.transport.fetch_format_data(remote_format)
    }

    fn on_render_format(&mut self, format: ClipboardFormatId) -> WinCliprdrResult<Option<ClipboardMessage>> {
        // Owning clipboard is not required when processing `WM_RENDERFORMAT` message
        if let Some(response) = self.get_remote_format_data(format)? {
            self.on_format_data_response(format, &response)?;
        }

        Ok(None)
    }

    /// Renders a format whose `WM_RENDERFORMAT` arrived while a handler was busy, so that later
    /// reads get the data even though that one went without.
    fn render_late(&mut self, format: ClipboardFormatId) -> WinCliprdrResult<()> {
        // Outside `WM_RENDERFORMAT`, data can only be set by the owner, with the clipboard open.
        let _clipboard = OwnedOsClipboard::new(self.window)?;
        // SAFETY: `GetClipboardOwner` is always safe to call
        if self.window != unsafe { GetClipboardOwner()? } {
            return Ok(());
        }

        self.on_render_format(format).map(|_| ())
    }

    fn on_render_all_formats(&mut self) -> WinCliprdrResult<Option<ClipboardMessage>> {
        // We need to be clipboard owner to be able to set all clipboard formats
        let _clipboard = match OwnedOsClipboard::new(self.window) {
            Ok(clipboard) => {
                // SAFETY: `GetClipboardOwner` is always safe to call
                if self.window != unsafe { GetClipboardOwner()? } {
                    // As per MSDN, we need to validate clipboard owner after opening clipboard
                    return Ok(None);
                }

                clipboard
            }
            Err(WinCliprdrError::ClipboardAccessDenied) => {
                // We don't own the clipboard anymore, we don't need to do anything
                return Ok(None);
            }
            Err(err) => {
                return Err(err);
            }
        };

        let formats = core::mem::take(&mut self.available_formats_on_remote);

        // Clearing clipboard is not required, just render all available formats

        for format in formats {
            if let Some(response) = self.get_remote_format_data(format)? {
                self.on_format_data_response(format, &response)?;
            }
        }

        Ok(None)
    }

    fn on_remote_format_list(
        &mut self,
        formats: &[ClipboardFormat],
        generation: u64,
    ) -> WinCliprdrResult<Option<ClipboardMessage>> {
        self.available_formats_on_remote.clear();
        self.remote_offer = None;

        // Clear previous format mapping
        self.remote_format_registry.clear();

        let mut local_format_ids = formats
            .iter()
            .filter(|format| is_portable_format(format))
            .filter_map(|format| {
                // `register` will return None if format is unknown/unsupported on the local machine,
                // so we need to filter them out.
                self.remote_format_registry.register(format)
            })
            .collect::<HashSet<_>>();

        filter_format_ids(&mut local_format_ids);

        let remote_file_list_format = formats.iter().find(|format| is_file_list_format(format));

        if let (Some(remote_file_list_format), Some(ids)) = (remote_file_list_format, self.file_format_ids) {
            if self.can_receive_files() {
                return self.offer_remote_files(remote_file_list_format.id(), ids, &local_format_ids, generation);
            }
        }

        if local_format_ids.is_empty() {
            return Ok(None);
        }

        // We need to be clipboard owner to be able to set clipboard data
        let mut clipboard = OwnedOsClipboard::new(self.window)?;
        // Before sending delayed-rendered data, we need to clear clipboard first.
        clipboard.clear()?;
        self.remote_data_object = None;

        let offered_formats = rewrite_format_set(local_format_ids.clone());

        for format in local_format_ids.into_iter() {
            clipboard.delay_render(format)?;
            // Store available format for `WM_RENDERALLFORMATS` processing.
            self.available_formats_on_remote.push(format);
        }

        self.remote_offer = Some(RemoteOffer {
            formats: offered_formats,
            data: HashMap::new(),
            at: Instant::now(),
        });

        Ok(None)
    }

    /// Puts a data object for the remote clipboard, files included, on the local clipboard.
    fn offer_remote_files(
        &mut self,
        remote_file_list_format: ClipboardFormatId,
        ids: FileFormatIds,
        local_format_ids: &HashSet<ClipboardFormatId>,
        generation: u64,
    ) -> WinCliprdrResult<Option<ClipboardMessage>> {
        let passthrough = local_format_ids
            .iter()
            .filter_map(|local_format| {
                let local = u16::try_from(local_format.value()).ok()?;
                let remote = self.remote_format_registry.local_to_remote(*local_format)?;
                Some((local, remote))
            })
            .collect();

        let data_object: IDataObject = RemoteDataObject::new(
            Rc::clone(&self.transport),
            generation,
            ids,
            remote_file_list_format,
            passthrough,
            self.mta_usage.is_some(),
        )
        .into();

        // SAFETY: OLE was initialized on this thread (`can_receive_files`).
        unsafe { OleSetClipboard(&data_object)? };

        debug!("Remote files are available on the local clipboard");
        self.remote_data_object = Some(data_object);

        Ok(None)
    }

    /// Puts off announcing a local copy while files are read from the remote: Windows servers fail
    /// the rest of the download once the client takes the clipboard. The latest local clipboard
    /// goes out when the download is done, unless the remote's has replaced it meanwhile.
    fn hold_update(&mut self) {
        if self.held_update {
            return;
        }

        debug!("Holding a local clipboard change back until the download from the remote is done");
        self.held_update = true;
        // SAFETY: `SetTimer` is always safe to call when `hwnd` is a valid window handle.
        unsafe { SetTimer(Some(self.window), IDT_CLIPBOARD_HELD, HELD_UPDATE_CHECK_MS, None) };
    }

    fn stop_holding_update(&mut self) {
        if !self.held_update {
            return;
        }

        self.held_update = false;
        // SAFETY: `KillTimer` is always safe to call when `hwnd` is a valid window handle.
        if let Err(error) = unsafe { KillTimer(Some(self.window), IDT_CLIPBOARD_HELD) } {
            debug!(%error, "Failed to stop the held clipboard change timer");
        }
    }

    fn handle_held_timer(&mut self) {
        if !self.held_update || self.transport.shared().downloading() {
            return;
        }

        self.stop_holding_update();
        if self.owns_clipboard() {
            debug!("Dropping a held local clipboard change: the remote's clipboard replaced it");
            return;
        }

        debug!("Sending the local clipboard change held back for a download");
        self.handle_event(BackendEvent::ClipboardUpdated);
    }

    /// Runs the check timer while the remote may have given up on files from here.
    fn update_upload_check(&mut self) {
        let watching = self.upload_watch.watching();
        if watching == self.upload_check_running {
            return;
        }

        self.upload_check_running = watching;
        if watching {
            // SAFETY: `SetTimer` is always safe to call when `hwnd` is a valid window handle.
            unsafe { SetTimer(Some(self.window), IDT_UPLOAD_CHECK, UPLOAD_CHECK_MS, None) };
        } else {
            // SAFETY: `KillTimer` is always safe to call when `hwnd` is a valid window handle.
            if let Err(error) = unsafe { KillTimer(Some(self.window), IDT_UPLOAD_CHECK) } {
                debug!(%error, "Failed to stop the upload check timer");
            }
        }
    }

    fn handle_upload_check(&mut self) {
        let local_files = &self.local_files;
        if self.upload_watch.check(crate::native_now_ms(), |clip_data_id| {
            local_files.is_locked(clip_data_id)
        }) {
            warn!("The remote stopped reading the files copied from here after something was copied there");
            self.transport
                .send(ClipboardMessage::Error(Box::new(WinCliprdrError::RemoteStoppedReading)));
        }

        self.update_upload_check();
    }

    fn on_session_started(&mut self) {
        self.stop_holding_update();
        self.upload_watch.clear();
        self.update_upload_check();
        self.channel_ready = false;
        self.remote_offer = None;
        self.transport.start_session();
        self.local_files.clear();
        // Its files belong to the previous channel and can't be fetched anymore.
        self.remove_remote_data_object();
    }

    fn on_ready(&mut self) -> WinCliprdrResult<Option<ClipboardMessage>> {
        self.channel_ready = true;

        // The format list sent while initializing could not include files: `Cliprdr` only
        // accepts a file list once the channel is ready, so offer them now.
        if !self.can_send_files() || self.owns_clipboard() || !self.local_clipboard_has_files() {
            return Ok(None);
        }

        self.on_clipboard_update()
    }

    fn local_clipboard_has_files(&self) -> bool {
        let is_available = |format: u32| {
            // SAFETY: `IsClipboardFormatAvailable` is always safe to call.
            unsafe { IsClipboardFormatAvailable(format) }.is_ok()
        };

        is_available(ClipboardFormatId::CF_HDROP.value())
            || self
                .file_format_ids
                .is_some_and(|ids| is_available(u32::from(ids.file_descriptor)))
    }

    /// Takes the remote data object off the clipboard, as it can't be served anymore, and lets go
    /// of the COM objects held, before OLE is uninitialized.
    fn shutdown(&mut self) {
        self.stop_holding_update();
        self.upload_watch.clear();
        self.update_upload_check();
        self.local_files.clear();
        self.remove_remote_data_object();
        // Applications may still hold the data object or its streams.
        self.transport.close();

        if let Some(cookie) = self.mta_usage.take() {
            // SAFETY: Balances `CoIncrementMTAUsage` in `new`.
            if let Err(error) = unsafe { CoDecrementMTAUsage(cookie) } {
                debug!(%error, "Failed to release the multithreaded apartment");
            }
        }
    }

    /// Takes the data object for remote files off the clipboard, if it is still there.
    fn remove_remote_data_object(&mut self) {
        if self.owns_ole_clipboard() {
            // SAFETY: OLE was initialized on this thread, as the data object was set.
            if let Err(error) = unsafe { OleSetClipboard(None) } {
                warn!(%error, "Failed to clear the remote files from the clipboard");
            }
        }

        self.remote_data_object = None;
    }

    fn fail_deferred_format_request(&mut self) {
        if matches!(self.retry_message, Some(BackendEvent::FormatDataRequest(_))) {
            self.retry_message = None;
            self.attempt = 0;
            // Displacing a deferred format request must not leave the remote request unanswered.
            self.transport
                .send(ClipboardMessage::SendFormatData(FormatDataResponse::new_error()));
        }
    }

    fn handle_event(&mut self, event: BackendEvent) {
        let result = match &event {
            BackendEvent::FormatDataRequest(request) => {
                self.fail_deferred_format_request();
                self.on_format_data_request(request)
            }
            BackendEvent::FormatDataResponse(_) | BackendEvent::RemoteFileList { .. } => {
                // The answer to a paste whose wait gave up.
                self.transport.drop_late_answer();
                Ok(None)
            }
            BackendEvent::RemoteFormatList(formats, generation) => {
                self.upload_watch.on_remote_format_list(crate::native_now_ms());
                self.update_upload_check();
                self.on_remote_format_list(formats, *generation)
            }

            BackendEvent::ClipboardUpdated if self.transport.shared().downloading() => {
                self.hold_update();
                Ok(None)
            }
            BackendEvent::ClipboardUpdated | BackendEvent::RemoteRequestsFormatList => {
                self.stop_holding_update();
                self.on_clipboard_update()
            }
            BackendEvent::RenderFormat(format) => self.on_render_format(*format),
            BackendEvent::RenderAllFormats => self.on_render_all_formats(),

            BackendEvent::SessionStarted => {
                self.on_session_started();
                Ok(None)
            }
            BackendEvent::DowngradedCapabilities(flags) => {
                debug!(?flags, "Clipboard capabilities negotiated");
                Ok(None)
            }
            BackendEvent::Ready => self.on_ready(),

            BackendEvent::FileContentsRequest(request) => {
                let size = self.local_files.file_size(request);
                self.upload_watch.on_request(request, size, crate::native_now_ms());
                self.update_upload_check();
                Ok(Some(ClipboardMessage::SendFileContentsResponse(
                    self.local_files.file_contents(request),
                )))
            }
            BackendEvent::FormatListResponse(accepted) => {
                self.local_files.acknowledge(*accepted);
                Ok(None)
            }
            BackendEvent::Lock(data_id) => {
                self.local_files.lock(data_id.0);
                Ok(None)
            }
            BackendEvent::Unlock(data_id) => {
                self.upload_watch.on_unlock(data_id.0);
                self.update_upload_check();
                self.local_files.unlock(data_id.0);
                Ok(None)
            }
        };

        let retry_err = match result {
            Ok(Some(message)) => {
                self.transport.send(message);
                None
            }
            Ok(None) => {
                // No message to send
                None
            }
            Err(err) => {
                // Some errors are retryable (e.g. access to clipboard is temporarily denied)
                if let WinCliprdrError::ClipboardAccessDenied = &err {
                    Some(err)
                } else {
                    self.transport.send(ClipboardMessage::Error(Box::new(err)));
                    None
                }
            }
        };

        match retry_err {
            None => {
                if self.retry_message.is_none() {
                    self.attempt = 0;
                }
            }
            Some(err) => {
                const MAX_PROCESSING_ATTEMPTS: u32 = 10;
                const PROCESSING_TIMEOUT_MS: u32 = 100;

                if self.retry_message.is_some() {
                    self.fail_deferred_format_request();
                    self.retry_message = None;
                    self.attempt = 0;
                }

                #[expect(clippy::arithmetic_side_effects)]
                // self.attempt can’t be greater than MAX_PROCESSING_ATTEMPTS, so the arithmetic is safe here
                if self.attempt < MAX_PROCESSING_ATTEMPTS {
                    self.attempt += 1;
                    self.retry_message = Some(event);

                    // SAFETY: `SetTimer` is always safe to call when `hwnd` is a valid window handle
                    unsafe {
                        SetTimer(
                            Some(self.window),
                            IDT_CLIPBOARD_RETRY,
                            self.attempt * PROCESSING_TIMEOUT_MS,
                            None,
                        )
                    };
                } else {
                    // Send error, retries limit exceeded
                    self.transport.send(ClipboardMessage::Error(Box::new(err)));
                }
            }
        }
    }

    fn handle_backend_event(&mut self) {
        if let Some(event) = self.transport.next_event() {
            self.handle_event(event);
        }
        // Otherwise no message has been received, spurious event
    }

    fn handle_retry_timer(&mut self) {
        // Timer is one-shot, we need to stop it immediately

        // SAFETY: `KillTimer` is always safe to call when `hwnd` is a valid window handle.
        if let Err(err) = unsafe { KillTimer(Some(self.window), IDT_CLIPBOARD_RETRY) } {
            error!("Failed to kill timer: {}", err);
        }

        if let Some(event) = self.retry_message.take() {
            self.handle_event(event);
        }
    }
}

/// The names of `formats` for logs, with the id for one that has none.
fn format_names(formats: &[ClipboardFormat]) -> Vec<String> {
    formats
        .iter()
        .map(|format| match format.name() {
            Some(name) => name.value().to_owned(),
            None => format!("#{}", format.id().value()),
        })
        .collect()
}

fn filter_format_ids(formats: &mut HashSet<ClipboardFormatId>) {
    let has_non_utf16_formats =
        formats.contains(&ClipboardFormatId::CF_TEXT) || formats.contains(&ClipboardFormatId::CF_OEMTEXT);

    let has_utf16_formats = formats.contains(&ClipboardFormatId::CF_UNICODETEXT);

    // Windows could implicitly convert `CF_UNICODETEXT` to `CF_TEXT`, so to avoid
    // character encoding issues with application which prefer non-unicode text, we need to remove
    // `CF_TEXT` and `CF_OEMTEXT` from the list of formats.
    if has_utf16_formats && has_non_utf16_formats {
        formats.remove(&ClipboardFormatId::CF_TEXT);
        formats.remove(&ClipboardFormatId::CF_OEMTEXT);
    }
}

/// The formats of a clipboard that are compared with what the remote offered: those an
/// announcement lists, without what Windows adds on its own: the `CF_LOCALE` that comes with
/// text, and the `CF_DIBV5` beside a `CF_DIB`. Which of the two bitmap formats came first isn't
/// known for the remote's, so both sides leave out `CF_DIBV5` whenever `CF_DIB` is there.
fn rewrite_format_set(mut formats: HashSet<ClipboardFormatId>) -> HashSet<ClipboardFormatId> {
    filter_format_ids(&mut formats);
    formats.remove(&ClipboardFormatId::CF_LOCALE);
    if formats.contains(&ClipboardFormatId::CF_DIB) {
        formats.remove(&ClipboardFormatId::CF_DIBV5);
    }
    formats
}

fn file_format_ids() -> Option<FileFormatIds> {
    let register = |name: &str| register_format_name(name).and_then(|id| u16::try_from(id.value()).ok());

    Some(FileFormatIds {
        file_descriptor: register(ClipboardFormatName::FILE_LIST.value())?,
        file_contents: register("FileContents")?,
        preferred_drop_effect: register(ClipboardFormatName::PREFERRED_DROP_EFFECT.value())?,
    })
}

fn is_current_ole_clipboard(data_object: &IDataObject) -> bool {
    // The `windows` binding folds S_FALSE ("not current") into `Ok`.
    windows::core::link!("ole32.dll" "system" fn OleIsCurrentClipboard(pdataobj: *mut c_void) -> HRESULT);

    // SAFETY: `data_object` is a valid interface pointer for the duration of the call.
    let result = unsafe { OleIsCurrentClipboard(data_object.as_raw()) };
    result == S_OK
}

/// State attached to the clipboard window through its subclass.
///
/// Some calls made while handling a message dispatch other messages to the same window before
/// returning: OLE calls into another process pump messages while they wait, and `EmptyClipboard`
/// lets other processes' `WM_RENDERFORMAT` requests through. A message arriving that way must
/// not touch the [`WinClipboardImpl`] already borrowed by the outer handler, so it is put off
/// until that handler returns.
///
/// The state is reference counted: [`crate::WinClipboard`] holds one reference, the subclass
/// another, and every running handler its own, so that nothing a handler on the stack uses is
/// freed under it, even when the clipboard is dropped from within one of its calls.
pub(crate) struct ClipboardWindowState {
    inner: UnsafeCell<WinClipboardImpl>,
    window: HWND,
    busy: Cell<bool>,
    /// When the burst of changes being waited out began; `None` when no change is waiting.
    settle_started: Cell<Option<Instant>>,
    /// The clipboard's sequence number when a change was last sent to the remote; zero before any.
    announced_sequence: Cell<u32>,
    /// Local id of the format that keeps a copy from clipboard monitors; `None` if it couldn't be registered.
    exclude_from_monitors: Option<u32>,
    missed_backend_events: Cell<u32>,
    missed_settle_timer: Cell<bool>,
    missed_retry_timer: Cell<bool>,
    missed_render_formats: RefCell<Vec<ClipboardFormatId>>,
    /// The clipboard was dropped while a handler was busy: the outermost one tears it down.
    teardown_requested: Cell<bool>,
    torn_down: Cell<bool>,
}

impl ClipboardWindowState {
    pub(crate) fn new(inner: WinClipboardImpl) -> Self {
        Self {
            window: inner.window,
            inner: UnsafeCell::new(inner),
            busy: Cell::new(false),
            settle_started: Cell::new(None),
            announced_sequence: Cell::new(0),
            exclude_from_monitors: register_format_name(EXCLUDE_FROM_MONITORS_FORMAT).map(|id| id.value()),
            missed_backend_events: Cell::new(0),
            missed_settle_timer: Cell::new(false),
            missed_retry_timer: Cell::new(false),
            missed_render_formats: RefCell::new(Vec::new()),
            teardown_requested: Cell::new(false),
            torn_down: Cell::new(false),
        }
    }

    /// Runs `f` with exclusive access to the implementation, then whatever was put off meanwhile.
    ///
    /// Returns `None` without running `f` when called re-entrantly.
    fn with_impl<R>(&self, f: impl FnOnce(&mut WinClipboardImpl, &Self) -> R) -> Option<R> {
        if self.busy.replace(true) {
            return None;
        }

        // SAFETY: `busy` was false, so no other reference to `inner` exists: every access goes
        // through this method, on the window's thread.
        let ctx = unsafe { &mut *self.inner.get() };

        let result = f(ctx, self);

        loop {
            if self.missed_backend_events.get() != 0 {
                self.missed_backend_events.set(self.missed_backend_events.get() - 1);
                ctx.handle_backend_event();
            } else if self.missed_settle_timer.replace(false) {
                self.on_settled(ctx);
            } else if self.missed_retry_timer.replace(false) {
                ctx.handle_retry_timer();
            } else {
                let Some(format) = self.missed_render_formats.borrow_mut().pop() else {
                    break;
                };
                if let Err(error) = ctx.render_late(format) {
                    debug!(%error, ?format, "Failed to render clipboard data late");
                }
            }
        }

        self.busy.set(false);
        Some(result)
    }

    /// The clipboard changed, or the embedder says it wrote it: waits for the writer to finish.
    ///
    /// Applications write the clipboard in several sessions a few milliseconds apart, so the
    /// first change of a burst isn't the whole copy. Each change restarts a short timer, up to a
    /// cap from the first, and the clipboard is read when it fires (see [`Self::on_settled`]).
    ///
    /// This needs no access to the implementation, so it also runs while a handler is busy.
    fn on_clipboard_changed(&self, what: &str) {
        // SAFETY: `GetClipboardSequenceNumber` is always safe to call.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        debug!(sequence, what, "Local clipboard change seen");

        let now = Instant::now();
        let started = match self.settle_started.get() {
            Some(started) => started,
            None => {
                self.settle_started.set(Some(now));
                now
            }
        };
        let wait = SETTLE_QUIET.min(SETTLE_CAP.saturating_sub(now.saturating_duration_since(started)));
        let wait_ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);

        // SAFETY: `SetTimer` is always safe to call when `hwnd` is a valid window handle. Setting
        // a timer that already exists restarts it.
        unsafe { SetTimer(Some(self.window), IDT_CLIPBOARD_SETTLE, wait_ms, None) };
    }

    /// A burst of clipboard changes ended: announces what the clipboard holds now, unless it
    /// can't or shouldn't go to the remote.
    ///
    /// Whether the application is in front plays no part: the clipboard doesn't say who copied
    /// into it, but what it holds does. The remote's own data (`owns_clipboard`) isn't offered
    /// back, a copy marked as to be left alone by clipboard monitors (a password) isn't offered
    /// either, and neither is a change that was already sent, or the remote's data that a clipboard
    /// manager put back (see [`WinClipboardImpl::looks_like_remote_rewrite`]).
    fn on_settled(&self, ctx: &mut WinClipboardImpl) {
        let changed_at = self.settle_started.replace(None).unwrap_or_else(Instant::now);
        // SAFETY: `KillTimer` is always safe to call when `hwnd` is a valid window handle.
        if let Err(error) = unsafe { KillTimer(Some(self.window), IDT_CLIPBOARD_SETTLE) } {
            debug!(%error, "Failed to stop the clipboard settle timer");
        }

        // SAFETY: `GetClipboardSequenceNumber` is always safe to call.
        let sequence = unsafe { GetClipboardSequenceNumber() };

        if ctx.owns_clipboard() {
            debug!(
                sequence,
                "Local clipboard change skipped: it holds data from the remote"
            );
            return;
        }

        if sequence != 0 && sequence == self.announced_sequence.get() {
            debug!(sequence, "Local clipboard change skipped: already announced");
            return;
        }

        if self.exclude_from_monitors.is_some_and(|format| {
            // SAFETY: `IsClipboardFormatAvailable` is always safe to call.
            unsafe { IsClipboardFormatAvailable(format) }.is_ok()
        }) {
            debug!(
                sequence,
                "Local clipboard change skipped: marked as excluded from clipboard monitors"
            );
            return;
        }

        if ctx.looks_like_remote_rewrite(changed_at) {
            debug!(
                sequence,
                "Local clipboard change skipped: looks like the remote's own data rewritten locally"
            );
            return;
        }

        self.announced_sequence.set(sequence);
        ctx.handle_event(BackendEvent::ClipboardUpdated);
    }
}

/// Gives up the [`crate::WinClipboard`] reference to `state`, tearing the clipboard down.
///
/// Must be called on the window's thread. If a handler is running further up the stack, the
/// teardown happens when it returns instead.
pub(crate) fn release(window: HWND, state: Rc<ClipboardWindowState>) {
    if state.busy.get() {
        state.teardown_requested.set(true);
        return;
    }

    teardown(window, &state);
}

/// Takes the remote data object off the clipboard, detaches the window and uninitializes OLE.
///
/// The caller holds a reference to `state` besides the subclass's, which this releases.
fn teardown(window: HWND, state: &ClipboardWindowState) {
    if state.torn_down.replace(true) {
        return;
    }

    // Not busy here: callers check, so this always runs.
    let ole_initialized = state
        .with_impl(|ctx, _| {
            ctx.shutdown();
            ctx.ole_available
        })
        .unwrap_or(false);

    // SAFETY: The format listener was registered when the clipboard was created.
    if let Err(error) = unsafe { RemoveClipboardFormatListener(window) } {
        debug!(%error, "Failed to remove clipboard listener");
    }

    // SAFETY: Removing our own subclass, on the window's thread.
    if unsafe { RemoveWindowSubclass(window, Some(clipboard_subproc), 0) }.as_bool() {
        // SAFETY: The subclass held a reference from `Rc::into_raw`, and can't use it anymore. The
        // caller's reference keeps `state` alive past this.
        drop(unsafe { Rc::from_raw(core::ptr::from_ref(state)) });
    } else {
        // Already removed on `WM_NCDESTROY`, with its reference.
        debug!("Clipboard window subclass already removed");
    }

    if ole_initialized {
        // SAFETY: Balances the successful `OleInitialize` made when the clipboard was created, on
        // the same thread, now that no call into OLE is on the stack.
        unsafe { OleUninitialize() };
    }
}

/// WinAPI event loop for clipboard processing
///
/// # Safety
///
/// This function should only be used for windows subclassing api via `SetWindowSubclass`, with
/// a reference to a [`ClipboardWindowState`] from `Rc::into_raw` as `data`.
pub(crate) unsafe extern "system" fn clipboard_subproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let subclass_reference = with_exposed_provenance::<ClipboardWindowState>(data);

    // This handler's own reference, so that the state outlives it even if the clipboard is torn
    // down by a call it makes.
    //
    // SAFETY: The subclass holds a reference from `Rc::into_raw`, valid while it is installed.
    unsafe { Rc::increment_strong_count(subclass_reference) };
    // SAFETY: Same as above; this takes over the count just added.
    let state = unsafe { Rc::from_raw(subclass_reference) };

    let result = match msg {
        // Last message of the window: the subclass goes, with its reference.
        WM_NCDESTROY => {
            // SAFETY: Removing our own subclass from within its procedure is allowed.
            if unsafe { RemoveWindowSubclass(hwnd, Some(clipboard_subproc), id) }.as_bool() {
                // SAFETY: The subclass can't use its reference anymore.
                drop(unsafe { Rc::from_raw(subclass_reference) });
            } else {
                error!("Failed to remove window subclass");
            }

            // SAFETY: `DefSubclassProc` is always safe to call in context of subclass event loop
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        // Sent by the OS when OS clipboard content is changed
        WM_CLIPBOARDUPDATE => {
            state.on_clipboard_changed("update");
            LRESULT(0)
        }
        // Posted by `WinClipboard::announce_local_change`: the embedder wrote the clipboard itself.
        WM_CLIPRDR_ANNOUNCE => {
            state.on_clipboard_changed("announce");
            LRESULT(0)
        }
        // Sent by the OS when delay-rendered data is requested for rendering.
        WM_RENDERFORMAT => {
            let format = ClipboardFormatId::new(u32::try_from(wparam.0).expect("should never truncate in practice"));
            if state
                .with_impl(|ctx, _| ctx.handle_event(BackendEvent::RenderFormat(format)))
                .is_none()
            {
                // The data has to be set before returning, and it can't be fetched right now: this
                // request goes without, but it is rendered once the busy handler returns.
                debug!(?format, "Clipboard data requested while busy; rendering it later");
                state.missed_render_formats.borrow_mut().push(format);
            }
            LRESULT(0)
        }
        // Sent by the OS when all delay-rendered data is requested for rendering.
        WM_RENDERALLFORMATS => {
            if state
                .with_impl(|ctx, _| ctx.handle_event(BackendEvent::RenderAllFormats))
                .is_none()
            {
                warn!("All clipboard data requested while busy; not rendered");
            }
            LRESULT(0)
        }
        // User event, a message was sent by the `Cliprdr` backend shim
        WM_CLIPRDR_BACKEND_EVENT => {
            if state.with_impl(|ctx, _| ctx.handle_backend_event()).is_none() {
                state
                    .missed_backend_events
                    .set(state.missed_backend_events.get().saturating_add(1));
            }
            LRESULT(0)
        }
        // A `WinClipboard` dropped on another thread handed its reference over.
        WM_CLIPRDR_RELEASE => {
            let address = lparam.0.cast_unsigned();
            // SAFETY: `WinClipboard::drop` posts a reference from `Rc::into_raw` as `lparam`.
            let reference = unsafe { Rc::from_raw(with_exposed_provenance::<ClipboardWindowState>(address)) };
            release(hwnd, reference);
            LRESULT(0)
        }
        // Retry timer. Some operations clipboard operations such as `OpenClipboard` are
        // fallible. We need to retry them a few times before giving up.
        // Repeats until the held change goes out; one missed while busy comes round again.
        WM_TIMER if wparam.0 == IDT_UPLOAD_CHECK => {
            let _ = state.with_impl(|ctx, _| ctx.handle_upload_check());
            LRESULT(0)
        }
        // Once per burst of local changes; one missed while busy is handled when the handler returns.
        WM_TIMER if wparam.0 == IDT_CLIPBOARD_SETTLE => {
            if state.with_impl(|ctx, state| state.on_settled(ctx)).is_none() {
                state.missed_settle_timer.set(true);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == IDT_CLIPBOARD_HELD => {
            let _ = state.with_impl(|ctx, _| ctx.handle_held_timer());
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == IDT_CLIPBOARD_RETRY => {
            if state.with_impl(|ctx, _| ctx.handle_retry_timer()).is_none() {
                state.missed_retry_timer.set(true);
            }
            LRESULT(0)
        }
        // Call next event handler in the subclass chain
        //
        // SAFETY: `DefSubclassProc` is always safe to call in context of subclass event loop
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    };

    // The clipboard was dropped by a call made from a handler: the outermost one tears it down.
    if state.teardown_requested.get() && !state.busy.get() {
        teardown(hwnd, &state);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str, terminated: bool) -> Vec<u8> {
        text.encode_utf16()
            .chain(terminated.then_some(0))
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    fn fingerprint(format: ClipboardFormatId, data: &[u8]) -> DataFingerprint {
        DataFingerprint::of(format, data).expect("a format that can be compared")
    }

    #[test]
    fn text_matches_with_or_without_its_terminator_or_padding() {
        let remote = fingerprint(ClipboardFormatId::CF_UNICODETEXT, &utf16("remote text", true));

        let mut padded = utf16("remote text", true);
        padded.extend_from_slice(&[0; 6]);

        assert!(remote.matches(ClipboardFormatId::CF_UNICODETEXT, &utf16("remote text", false)));
        assert!(remote.matches(ClipboardFormatId::CF_UNICODETEXT, &padded));
    }

    #[test]
    fn other_text_does_not_match() {
        let remote = fingerprint(ClipboardFormatId::CF_UNICODETEXT, &utf16("remote text", true));

        assert!(!remote.matches(ClipboardFormatId::CF_UNICODETEXT, &utf16("remote tex", true)));
        assert!(!remote.matches(ClipboardFormatId::CF_UNICODETEXT, &utf16("remote texT", true)));
        assert!(!remote.matches(ClipboardFormatId::CF_UNICODETEXT, &utf16("remote text and more", true)));
        assert!(!remote.matches(ClipboardFormatId::CF_UNICODETEXT, &[]));
    }

    #[test]
    fn a_bitmap_matches_with_padding_but_not_with_other_pixels() {
        let mut dib = vec![40, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0, 32, 0];
        dib.extend_from_slice(&[0x80; 16]);
        let remote = fingerprint(ClipboardFormatId::CF_DIB, &dib);

        let mut padded = dib.clone();
        padded.extend_from_slice(&[0; 8]);
        let mut other = dib.clone();
        other[20] = 0x7f;

        assert!(remote.matches(ClipboardFormatId::CF_DIB, &dib));
        assert!(remote.matches(ClipboardFormatId::CF_DIB, &padded));
        assert!(!remote.matches(ClipboardFormatId::CF_DIB, &other));
        assert!(!remote.matches(ClipboardFormatId::CF_DIB, &dib[..dib.len() - 1]));
    }

    #[test]
    fn only_text_and_bitmaps_are_compared() {
        assert!(DataFingerprint::of(ClipboardFormatId::new(0xc004), b"<html>").is_none());
        assert!(DataFingerprint::of(ClipboardFormatId::CF_DIBV5, &[1; 8]).is_none());
        assert!(DataFingerprint::of(ClipboardFormatId::CF_DIB, &vec![1; FINGERPRINT_MAX_BYTES + 1]).is_none());
    }

    #[test]
    fn what_windows_adds_on_its_own_is_left_out() {
        let set = |ids: &[ClipboardFormatId]| ids.iter().copied().collect::<HashSet<_>>();

        assert_eq!(
            rewrite_format_set(set(&[ClipboardFormatId::CF_DIB, ClipboardFormatId::CF_DIBV5])),
            set(&[ClipboardFormatId::CF_DIB])
        );
        assert_eq!(
            rewrite_format_set(set(&[ClipboardFormatId::CF_DIBV5])),
            set(&[ClipboardFormatId::CF_DIBV5])
        );
        assert_eq!(
            rewrite_format_set(set(&[ClipboardFormatId::CF_UNICODETEXT, ClipboardFormatId::CF_TEXT])),
            set(&[ClipboardFormatId::CF_UNICODETEXT])
        );
        assert_eq!(
            rewrite_format_set(set(&[ClipboardFormatId::CF_UNICODETEXT, ClipboardFormatId::CF_LOCALE])),
            set(&[ClipboardFormatId::CF_UNICODETEXT])
        );
    }
}
