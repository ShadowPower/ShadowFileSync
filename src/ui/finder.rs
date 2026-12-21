//! Finder sends kAEOpenDocuments Apple events, including on cold launch.
//! Queue paths for the normal import preview without replacing the window
//! framework's NSApplicationDelegate or running a batch job.
use crate::safety::MutexExt;
use objc2::{MainThreadOnly, define_class, msg_send, rc::Retained, sel};
use objc2_foundation::{
    MainThreadMarker, NSAppleEventDescriptor as Descriptor, NSAppleEventManager, NSObject,
};
use std::{collections::VecDeque, path::PathBuf, sync::Mutex};

const CORE: u32 = u32::from_be_bytes(*b"aevt");
const OPEN: u32 = u32::from_be_bytes(*b"odoc");
const ITEMS: u32 = u32::from_be_bytes(*b"----");
// Keep each Open Documents event intact. Two unrelated single-folder
// requests must never become the two sides of a synchronization pair.
#[derive(Default)]
pub(super) struct Request {
    dirs: Vec<PathBuf>,
    docs: Vec<PathBuf>,
}
static REQUESTS: Mutex<VecDeque<Request>> = Mutex::new(VecDeque::new());
static WAKE: Mutex<Option<cpui::Waker>> = Mutex::new(None);

fn documents(event: &Descriptor) -> Option<Request> {
    let list = event.paramDescriptorForKeyword(ITEMS)?;
    let mut request = Request::default();
    for i in 1..=list.numberOfItems() {
        let Some(url) = list
            .descriptorAtIndex(i)
            .and_then(|item| item.fileURLValue())
        else {
            continue;
        };
        if !url.isFileURL() {
            continue;
        }
        let Some(path) = url.to_file_path() else {
            continue;
        };
        if url.hasDirectoryPath() {
            request.dirs.push(path);
        } else if path.extension().is_some_and(|ext| {
            ["ffs_gui", "ffs_batch", "ffs_real"]
                .iter()
                .any(|kind| ext.eq_ignore_ascii_case(kind))
        }) {
            request.docs.push(path);
        }
    }
    (!request.dirs.is_empty() || !request.docs.is_empty()).then_some(request)
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "ShadowFileSyncDocumentHandler"]
    pub(super) struct Handler;
    impl Handler {
        #[unsafe(method(openDocuments:withReplyEvent:))]
        fn open(&self,event:&Descriptor,_reply:Option<&Descriptor>){
            if let Some(request) = documents(event) {
                REQUESTS.lock_ok().push_back(request);
                if let Some(waker)=WAKE.lock_ok().as_ref(){waker.wake();}
            }
        }
    }
);

pub(super) struct Guard(#[allow(dead_code)] Retained<Handler>);
impl Drop for Guard {
    fn drop(&mut self) {
        NSAppleEventManager::sharedAppleEventManager()
            .removeEventHandlerForEventClass_andEventID(CORE, OPEN);
    }
}

pub(super) fn install() -> Guard {
    let main = MainThreadMarker::new().expect("Finder events require the main thread");
    let _app = objc2_app_kit::NSApplication::sharedApplication(main);
    // SAFETY: NSObject init has no arguments. The selector is implemented
    // above with the two descriptor arguments required by NSAppleEventManager.
    unsafe {
        let handler: Retained<Handler> = msg_send![Handler::alloc(main), init];
        NSAppleEventManager::sharedAppleEventManager()
            .setEventHandler_andSelector_forEventClass_andEventID(
                &handler,
                sel!(openDocuments:withReplyEvent:),
                CORE,
                OPEN,
            );
        Guard(handler)
    }
}
pub(super) fn pending(app: &mut cpui::AppControl<'_>) -> bool {
    WAKE.lock_ok().get_or_insert_with(|| app.waker());
    !REQUESTS.lock_ok().is_empty()
}
pub(super) fn take() -> Option<Request> {
    REQUESTS.lock_ok().pop_front()
}

impl super::Desktop {
    pub(super) fn queue_finder(&mut self, Request { dirs, docs }: Request) {
        self.queue_import(&docs);
        for group in dirs.chunks(2) {
            let mut job = self.settings.new_job();
            let name = group[0]
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| group[0].display().to_string());
            job.name = name;
            job.pairs = vec![crate::model::Pair {
                left: group[0].display().to_string(),
                right: group
                    .get(1)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                ..Default::default()
            }];
            self.incoming.jobs.push(job);
        }
    }
}

#[test]
fn multiple_finder_documents_keep_spaces_unicode_and_case() {
    use objc2_foundation::NSURL;
    let event =
        Descriptor::appleEventWithEventClass_eventID_targetDescriptor_returnID_transactionID(
            CORE, OPEN, None, -1, 0,
        );
    let list = Descriptor::listDescriptor();
    let paths = [
        "/tmp/项目 一.ffs_gui",
        "/tmp/x.FFS_BATCH",
        "/tmp/a.ffs_real",
        "/tmp/ignored.txt",
    ];
    for path in paths {
        let url = NSURL::from_file_path(path).unwrap();
        list.insertDescriptor_atIndex(&Descriptor::descriptorWithFileURL(&url), 0);
    }
    let folder = NSURL::from_directory_path("/tmp/未挂载的目录.ffs_gui").unwrap();
    list.insertDescriptor_atIndex(&Descriptor::descriptorWithFileURL(&folder), 0);
    event.setParamDescriptor_forKeyword(&list, ITEMS);
    let request = documents(&event).unwrap();
    assert_eq!(request.dirs, vec![folder.to_file_path().unwrap()]);
    assert_eq!(
        request.docs,
        paths[..3].iter().map(PathBuf::from).collect::<Vec<_>>()
    );
}
