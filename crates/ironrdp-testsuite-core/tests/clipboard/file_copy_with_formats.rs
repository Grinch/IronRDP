//! Tests for `Cliprdr::initiate_file_copy_with_formats`: a file list offered together with
//! other formats that are on the local clipboard at the same time (an image saved to a file).
//!
//! 1. The `FormatList` holds the file list, the drop effect, then the extras.
//! 2. Requests for an extra format reach the backend; requests for the file list and the drop
//!    effect are still answered inline, whatever ids they were given.
//! 3. Extras that would shadow the file transfer formats are dropped, and an extra whose id
//!    equals the usual file list id moves the file list to another id.
//! 4. File contents requests, lock snapshots and outgoing lock release behave as for
//!    `initiate_file_copy`, which itself is unchanged when no extras are given.

use core::cell::Cell;
use std::sync::{Arc, Mutex};

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, ClipboardPdu,
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, FormatList, LockDataId,
};
use ironrdp_core::AsAny;
use ironrdp_svc::{SvcMessage, SvcProcessor as _};

use ironrdp_testsuite_core::clipboard::init_ready_client_with_backend;

macro_rules! decode_pdu {
    ($msg:expr => $bytes:ident, $pdu:ident) => {
        let $bytes = ($msg).encode_unframed_pdu().unwrap();
        let $pdu = ironrdp_core::decode::<ClipboardPdu<'_>>(&$bytes).unwrap();
    };
}

#[derive(Debug, Default)]
struct Seen {
    format_data_requests: Vec<ClipboardFormatId>,
    file_contents_requests: Vec<u32>,
}

/// Locking backend that records the requests it is asked to answer.
#[derive(Debug)]
struct SeenBackend {
    seen: Arc<Mutex<Seen>>,
    clock_ms: Cell<u64>,
}

impl CliprdrBackend for SeenBackend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
    }
    fn on_ready(&mut self) {}
    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, _: &[ClipboardFormat]) {}
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.seen.lock().unwrap().format_data_requests.push(request.format);
    }
    fn on_format_data_response(&mut self, _: FormatDataResponse<'_>) {}
    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.seen.lock().unwrap().file_contents_requests.push(request.stream_id);
    }
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
    fn now_ms(&self) -> u64 {
        self.clock_ms.get()
    }
    fn elapsed_ms(&self, since: u64) -> u64 {
        self.now_ms().saturating_sub(since)
    }
}

impl AsAny for SeenBackend {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }
}

fn client() -> (CliprdrClient, Arc<Mutex<Seen>>) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let backend = SeenBackend {
        seen: Arc::clone(&seen),
        clock_ms: Cell::new(0),
    };
    (init_ready_client_with_backend(Box::new(backend)), seen)
}

fn png(id: u32) -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::new(id)).with_name(ClipboardFormatName::new_static("PNG"))
}

fn dib() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::CF_DIB)
}

fn files() -> Vec<FileDescriptor> {
    vec![FileDescriptor::new("shot.png").with_file_size(10)]
}

/// The formats of the single `FormatList` in `messages` (the last message).
fn sent_formats(messages: &[SvcMessage]) -> Vec<ClipboardFormat> {
    decode_pdu!(messages.last().unwrap() => bytes, pdu);
    let ClipboardPdu::FormatList(list) = pdu else {
        panic!("expected FormatList, got {pdu:?}");
    };
    list.get_formats(true).unwrap()
}

fn id_named(formats: &[ClipboardFormat], name: &ClipboardFormatName) -> ClipboardFormatId {
    formats
        .iter()
        .find(|f| f.name.as_ref() == Some(name))
        .unwrap_or_else(|| panic!("{name:?} missing from {formats:#?}"))
        .id
}

fn process(cliprdr: &mut CliprdrClient, pdu: ClipboardPdu<'_>) -> Vec<SvcMessage> {
    cliprdr.process(&ironrdp_core::encode_vec(&pdu).unwrap()).unwrap()
}

#[test]
fn format_list_holds_files_drop_effect_then_extras() {
    let (mut cliprdr, _) = client();
    let messages: Vec<SvcMessage> = cliprdr
        .initiate_file_copy_with_formats(files(), &[dib(), png(0xC200)])
        .unwrap()
        .into();
    assert_eq!(messages.len(), 1);

    let formats = sent_formats(&messages);
    assert_eq!(formats.len(), 4, "{formats:#?}");
    assert_eq!(formats[0].name, Some(ClipboardFormatName::FILE_LIST));
    assert_eq!(formats[1].name, Some(ClipboardFormatName::PREFERRED_DROP_EFFECT));
    assert_eq!(formats[2], dib());
    assert_eq!(formats[3], png(0xC200));
    // The usual ids are kept when no extra uses them.
    assert_eq!(formats[0].id, ClipboardFormatId::new(0xC0FE));
    assert_eq!(formats[1].id, ClipboardFormatId::new(0xC0FD));
}

#[test]
fn extra_format_requests_reach_the_backend_and_file_requests_stay_inline() {
    let (mut cliprdr, seen) = client();
    let messages: Vec<SvcMessage> = cliprdr
        .initiate_file_copy_with_formats(files(), &[dib(), png(0xC200)])
        .unwrap()
        .into();
    let formats = sent_formats(&messages);

    for id in [ClipboardFormatId::CF_DIB, ClipboardFormatId::new(0xC200)] {
        let out = process(
            &mut cliprdr,
            ClipboardPdu::FormatDataRequest(FormatDataRequest { format: id }),
        );
        assert!(out.is_empty(), "the backend answers later");
    }
    assert_eq!(
        seen.lock().unwrap().format_data_requests,
        [ClipboardFormatId::CF_DIB, ClipboardFormatId::new(0xC200)]
    );

    let drop_effect = id_named(&formats, &ClipboardFormatName::PREFERRED_DROP_EFFECT);
    let out = process(
        &mut cliprdr,
        ClipboardPdu::FormatDataRequest(FormatDataRequest { format: drop_effect }),
    );
    assert_eq!(out.len(), 1);
    decode_pdu!(out[0] => b, pdu);
    let ClipboardPdu::FormatDataResponse(response) = pdu else {
        panic!("expected response");
    };
    assert_eq!(response.data(), &[1, 0, 0, 0]);

    let file_list = id_named(&formats, &ClipboardFormatName::FILE_LIST);
    let out = process(
        &mut cliprdr,
        ClipboardPdu::FormatDataRequest(FormatDataRequest { format: file_list }),
    );
    assert_eq!(out.len(), 1);
    decode_pdu!(out[0] => b2, pdu2);
    let ClipboardPdu::FormatDataResponse(response) = pdu2 else {
        panic!("expected response");
    };
    assert!(!response.is_error());
    assert!(!response.data().is_empty());
    assert_eq!(
        seen.lock().unwrap().format_data_requests.len(),
        2,
        "nothing more reached the backend"
    );
}

#[test]
fn an_extra_using_the_file_list_id_moves_the_file_list() {
    let (mut cliprdr, seen) = client();
    let clashing = png(0xC0FE);
    let messages: Vec<SvcMessage> = cliprdr
        .initiate_file_copy_with_formats(files(), core::slice::from_ref(&clashing))
        .unwrap()
        .into();
    let formats = sent_formats(&messages);

    let file_list = id_named(&formats, &ClipboardFormatName::FILE_LIST);
    let drop_effect = id_named(&formats, &ClipboardFormatName::PREFERRED_DROP_EFFECT);
    assert_ne!(file_list.value(), 0xC0FE);
    assert_ne!(file_list, drop_effect);
    assert_ne!(drop_effect.value(), 0xC0FE);
    let ids: Vec<_> = formats.iter().map(|f| f.id).collect();
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        ids.len(),
        "ids are unique: {ids:?}"
    );
    assert_eq!(formats.last().unwrap(), &clashing);

    // The list is answered at its new id; the PNG at 0xC0FE goes to the backend.
    let out = process(
        &mut cliprdr,
        ClipboardPdu::FormatDataRequest(FormatDataRequest { format: file_list }),
    );
    assert_eq!(out.len(), 1);
    decode_pdu!(out[0] => b, pdu);
    let ClipboardPdu::FormatDataResponse(response) = pdu else {
        panic!("expected response");
    };
    assert!(!response.is_error() && !response.data().is_empty());

    process(
        &mut cliprdr,
        ClipboardPdu::FormatDataRequest(FormatDataRequest {
            format: ClipboardFormatId::new(0xC0FE),
        }),
    );
    assert_eq!(
        seen.lock().unwrap().format_data_requests,
        [ClipboardFormatId::new(0xC0FE)]
    );
}

#[test]
fn an_extra_using_the_drop_effect_id_also_moves_it() {
    let (mut cliprdr, _) = client();
    let messages: Vec<SvcMessage> = cliprdr
        .initiate_file_copy_with_formats(files(), &[png(0xC0FD), png(0xC0FE)])
        .unwrap()
        .into();
    let formats = sent_formats(&messages);
    let ids: Vec<_> = formats.iter().map(|f| f.id.value()).collect();
    assert_eq!(ids[0], 0xC0FC);
    assert_eq!(ids[1], 0xC0FB);
    assert_eq!(&ids[2..], [0xC0FD, 0xC0FE]);
}

#[test]
fn reserved_names_and_repeated_ids_are_dropped() {
    let (mut cliprdr, _) = client();
    let extras = [
        ClipboardFormat::new(ClipboardFormatId::new(0xC300))
            .with_name(ClipboardFormatName::new_static("FileGroupDescriptorW")),
        ClipboardFormat::new(ClipboardFormatId::new(0xC301)).with_name(ClipboardFormatName::new_static("filecontents")),
        ClipboardFormat::new(ClipboardFormatId::new(0xC302))
            .with_name(ClipboardFormatName::new_static("PREFERRED DROPEFFECT")),
        dib(),
        dib(),
    ];
    let messages: Vec<SvcMessage> = cliprdr
        .initiate_file_copy_with_formats(files(), &extras)
        .unwrap()
        .into();
    let formats = sent_formats(&messages);
    assert_eq!(formats.len(), 3, "{formats:#?}");
    assert_eq!(formats[2], dib());
    assert_eq!(
        formats
            .iter()
            .filter(|f| f.name.as_ref() == Some(&ClipboardFormatName::FILE_LIST))
            .count(),
        1
    );
}

#[test]
fn file_contents_requests_and_locks_work_with_extras() {
    let (mut cliprdr, seen) = client();
    cliprdr.initiate_file_copy_with_formats(files(), &[dib()]).unwrap();

    process(
        &mut cliprdr,
        ClipboardPdu::FileContentsRequest(FileContentsRequest {
            stream_id: 77,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        }),
    );
    assert_eq!(seen.lock().unwrap().file_contents_requests, [77]);

    assert_eq!(cliprdr.__test_locked_file_lists().len(), 0);
    process(&mut cliprdr, ClipboardPdu::LockData(LockDataId(42)));
    assert_eq!(cliprdr.__test_locked_file_lists().len(), 1);
    assert_eq!(cliprdr.__test_locked_file_lists()[&42].files[0].name, "shot.png");
}

#[test]
fn an_outgoing_lock_in_use_is_kept_with_extras() {
    let (mut cliprdr, _) = client();

    // Two remote file lists => two outgoing download locks.
    let mut lock_ids = Vec::new();
    for _ in 0..2 {
        let remote = FormatList::new_unicode(
            &[ClipboardFormat::new(ClipboardFormatId::new(49171)).with_name(ClipboardFormatName::FILE_LIST)],
            true,
        )
        .unwrap();
        let messages = process(&mut cliprdr, ClipboardPdu::FormatList(remote));
        decode_pdu!(messages[1] => _b, lock_pdu);
        let ClipboardPdu::LockData(id) = lock_pdu else {
            panic!("expected LockData, got {lock_pdu:?}");
        };
        lock_ids.push(id.0);
    }
    let (idle, busy) = (lock_ids[0], lock_ids[1]);

    let lock = cliprdr.__test_outgoing_locks_mut().get_mut(&busy).unwrap();
    lock.used = true;
    lock.last_used_at_ms = lock.created_at_ms;

    let messages: Vec<SvcMessage> = cliprdr
        .initiate_file_copy_with_formats(files(), &[dib()])
        .unwrap()
        .into();
    assert_eq!(messages.len(), 2, "expected 1 Unlock PDU + 1 FormatList");
    decode_pdu!(messages[0] => _b0, pdu0);
    assert!(
        matches!(&pdu0, ClipboardPdu::UnlockData(id) if id.0 == idle),
        "only the idle lock is unlocked, got {pdu0:?}"
    );
    assert_eq!(sent_formats(&messages).len(), 3);
    assert!(cliprdr.__test_outgoing_locks().get(&busy).unwrap().kept_past_local_copy);
    assert!(!cliprdr.__test_outgoing_locks().contains_key(&idle));
}

#[test]
fn without_extras_the_format_list_is_what_initiate_file_copy_always_sent() {
    let (mut plain, _) = client();
    let (mut with_none, _) = client();

    let a: Vec<SvcMessage> = plain.initiate_file_copy(files()).unwrap().into();
    let b: Vec<SvcMessage> = with_none.initiate_file_copy_with_formats(files(), &[]).unwrap().into();
    assert_eq!(
        a[0].encode_unframed_pdu().unwrap(),
        b[0].encode_unframed_pdu().unwrap(),
        "identical bytes"
    );

    let formats = sent_formats(&a);
    assert_eq!(
        formats,
        [
            ClipboardFormat::new(ClipboardFormatId::new(0xC0FE)).with_name(ClipboardFormatName::FILE_LIST),
            ClipboardFormat::new(ClipboardFormatId::new(0xC0FD)).with_name(ClipboardFormatName::PREFERRED_DROP_EFFECT),
        ]
    );
}
