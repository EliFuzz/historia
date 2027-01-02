use std::cell::{Cell, RefCell};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSCollectionView, NSPanel, NSTextField};
use objc2_foundation::{
    MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSString,
};

use super::collection::DataSource;
use crate::hud::state::ItemKind;
use crate::platform::macos::objc_utils;

struct Hud {
    panel: Retained<NSPanel>,
    ds: Retained<DataSource>,
    cv: Retained<NSCollectionView>,
    search_field: Retained<NSTextField>,
    _search_delegate: Retained<SearchDelegate>,
}

impl Hud {
    fn new(mtm: MainThreadMarker) -> Self {
        let search_delegate = SearchDelegate::new(mtm);
        let (panel, ds, cv, search_field) = super::panel::create_hud_panel(mtm, &search_delegate);
        Self {
            panel,
            ds,
            cv,
            search_field,
            _search_delegate: search_delegate,
        }
    }

    fn reload(&mut self, f: impl FnOnce(&DataSource)) {
        f(&self.ds);
        self.cv.reloadData();
        for view in self.cv.subviews().iter() {
            if view.isHidden() {
                view.removeFromSuperview();
            }
        }
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        self.panel.orderOut(None);
        self.panel.setContentView(None);
        self.cv.setDataSource(None);
        unsafe {
            let _: () = msg_send![&*self.search_field, setDelegate: std::ptr::null::<AnyObject>()];
        }
    }
}

thread_local! {
    static UI: RefCell<Option<Hud>> = const { RefCell::new(None) };
    static TARGET: RefCell<Option<Retained<ActionTarget>>> = const { RefCell::new(None) };
    static SKIP: Cell<bool> = const { Cell::new(false) };
}

pub fn init_targets(mtm: MainThreadMarker) {
    TARGET.with(|t| *t.borrow_mut() = Some(ActionTarget::new(mtm)));
}

pub fn set_skip_next_capture() {
    SKIP.with(|s| s.set(true));
}

pub fn should_skip_capture() -> bool {
    SKIP.with(|s| {
        let v = s.get();
        s.set(false);
        v
    })
}

pub fn toggle_panel() {
    if is_panel_visible() {
        hide_panel();
    } else {
        show_panel();
    }
}

pub fn show_panel() {
    objc2::rc::autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().unwrap();
        UI.with(|ui| {
            let mut ui = ui.borrow_mut();
            let hud = ui.get_or_insert_with(|| Hud::new(mtm));
            super::panel::reposition_panel(&hud.panel, mtm);
            hud.panel.orderFrontRegardless();
            hud.panel.makeKeyWindow();
            hud.search_field.setStringValue(&NSString::from_str(""));
            hud.reload(|ds| ds.set_filter(""));
            scroll_to_start(&hud.cv);
            unsafe {
                let _: bool = msg_send![&*hud.panel, makeFirstResponder: &*hud.search_field];
            }
        });
    });
}

pub fn hide_panel() {
    objc2::rc::autoreleasepool(|_| {
        super::card_preview::cancel_thumbnails();
        let hud = UI.with(|ui| ui.borrow_mut().take());
        drop(hud);
        unsafe {
            let _: () = msg_send![objc_utils::ns_app(), hide: std::ptr::null::<AnyObject>()];
        }
    });
}

pub fn is_panel_visible() -> bool {
    UI.with(|ui| {
        ui.borrow()
            .as_ref()
            .is_some_and(|hud| hud.panel.isVisible())
    })
}

pub fn copy_item_at_display_index(idx: usize) {
    let item = UI.with(|ui| {
        ui.borrow()
            .as_ref()
            .and_then(|hud| hud.ds.item_at_display_index(idx))
    });
    let Some(item) = item else {
        return;
    };
    set_skip_next_capture();
    restore_to_clipboard(&item);
    hide_panel();
}

pub fn delete_item_by_id(id: usize) {
    crate::hud::persistence::remove_by_id(id);
    with_ds_reload(|ds| ds.refresh());
}
pub fn delete_all() {
    crate::hud::persistence::clear();
    with_ds_reload(|ds| ds.refresh());
}
pub fn filter_items(q: &str) {
    with_ds_reload(|ds| ds.set_filter(q));
}
pub fn paste_into_search() {
    unsafe {
        let pb: *mut AnyObject =
            msg_send![AnyClass::get(c"NSPasteboard").unwrap(), generalPasteboard];
        let text: *const NSString =
            msg_send![pb, stringForType: &*NSString::from_str(crate::hud::state::UTI_PLAIN_TEXT)];
        if text.is_null() {
            return;
        }
        let q = (*text).to_string();
        UI.with(|ui| {
            if let Some(hud) = ui.borrow().as_ref() {
                hud.search_field.setStringValue(&*text);
            }
        });
        filter_items(&q);
    }
}
pub fn select_search_text() {
    UI.with(|ui| {
        if let Some(hud) = ui.borrow().as_ref() {
            unsafe {
                let _: () =
                    msg_send![&*hud.search_field, selectText: std::ptr::null::<AnyObject>()];
            }
        }
    });
}

pub fn add_clipboard_item(
    content: String,
    app_name: String,
    kind: ItemKind,
    image_data: Option<(String, &[u8])>,
) {
    let img = image_data.as_ref().map(|(t, d)| (t.as_str(), *d));
    crate::hud::persistence::add_item(content, app_name, kind, img);
    enforce_store_limits();
}

fn enforce_store_limits() {
    let settings = crate::hud::settings::get();
    crate::hud::persistence::enforce_limits(
        settings.items_limit.value(),
        settings.retention_period.as_secs(),
    );
    with_ds_reload(|ds| ds.refresh());
}

pub fn action_target() -> Option<Retained<ActionTarget>> {
    TARGET.with(|t| t.borrow().clone())
}

fn with_ds_reload(f: impl FnOnce(&DataSource)) {
    if !is_panel_visible() {
        return;
    }
    UI.with(|ui| {
        if let Some(hud) = ui.borrow_mut().as_mut() {
            hud.reload(f);
        }
    });
}

fn scroll_to_start(cv: &NSCollectionView) {
    unsafe {
        let sv: *mut AnyObject = msg_send![cv, enclosingScrollView];
        if sv.is_null() {
            return;
        }
        let clip: *mut AnyObject = msg_send![sv, contentView];
        if clip.is_null() {
            return;
        }
        let _: () = msg_send![clip, scrollToPoint: NSPoint::ZERO];
        let _: () = msg_send![sv, reflectScrolledClipView: clip];
    }
}

fn restore_to_clipboard(item: &crate::hud::state::ClipboardItem) {
    unsafe {
        let pb: *mut AnyObject =
            msg_send![AnyClass::get(c"NSPasteboard").unwrap(), generalPasteboard];
        let _: i64 = msg_send![pb, clearContents];
        if let Some(ref blob) = item.blob_path {
            let Some((uti, data)) = crate::hud::persistence::load_blob_data(blob) else {
                return;
            };
            let ns_type = NSString::from_str(&uti);
            let ns_data: *mut AnyObject = msg_send![AnyClass::get(c"NSData").unwrap(), dataWithBytes: data.as_ptr() as *const std::ffi::c_void, length: data.len()];
            if !ns_data.is_null() {
                let _: bool = msg_send![pb, setData: ns_data, forType: &*ns_type];
            }
            return;
        }
        let (s, uti) = match &item.kind {
            ItemKind::Text | ItemKind::Color(_) => {
                (item.content.clone(), crate::hud::state::UTI_PLAIN_TEXT)
            }
            _ => (
                format!("file://{}", item.content),
                crate::hud::state::UTI_FILE_URL,
            ),
        };
        let ns = NSString::from_str(&s);
        let key = NSString::from_str(uti);
        let _: bool = msg_send![pb, setString: &*ns, forType: &*key];
    }
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "HSTActionTarget"]
    pub(crate) struct ActionTarget;
    unsafe impl NSObjectProtocol for ActionTarget {}
    impl ActionTarget {
        #[unsafe(method(deleteItem:))]
        fn delete_item(&self, sender: &AnyObject) { let tag: isize = unsafe { msg_send![sender, tag] }; delete_item_by_id(tag as usize); }
        #[unsafe(method(deleteAllItems:))]
        fn delete_all_items(&self, _: &AnyObject) { delete_all(); }
        #[unsafe(method(selectItem:))]
        fn select_item(&self, sender: &AnyObject) { let tag: isize = unsafe { msg_send![sender, tag] }; copy_item_at_display_index(tag as usize); }
        #[unsafe(method(showSettingsMenu:))]
        fn show_settings(&self, sender: &AnyObject) { crate::platform::macos::settings_menu::show_menu(sender); }
        #[unsafe(method(handleRetention:))]
        fn retention(&self, sender: &AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            let Some(&p) = crate::hud::settings::RetentionPeriod::ALL.get(tag as usize) else { return };
            crate::hud::settings::set_retention_period(p);
            enforce_store_limits();
        }
        #[unsafe(method(handleItemsLimit:))]
        fn items_limit(&self, sender: &AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            let Some(&l) = crate::hud::settings::ItemsLimit::ALL.get(tag as usize) else { return };
            crate::hud::settings::set_items_limit(l);
            enforce_store_limits();
        }
        #[unsafe(method(handleQuit:))]
        fn quit(&self, _: &AnyObject) { unsafe { let _: () = msg_send![objc_utils::ns_app(), terminate: std::ptr::null::<AnyObject>()]; } }
    }
);

impl ActionTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    #[name = "HSTSearchDelegate"]
    pub(crate) struct SearchDelegate;
    unsafe impl NSObjectProtocol for SearchDelegate {}
    impl SearchDelegate {
        #[unsafe(method(controlTextDidChange:))]
        fn text_changed(&self, n: &NSNotification) {
            unsafe {
                let obj: *mut AnyObject = msg_send![n, object];
                if obj.is_null() { return; }
                let s: *const NSString = msg_send![&*obj, stringValue];
                if s.is_null() { return; }
                filter_items(&(*s).to_string());
            }
        }
    }
);

impl SearchDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
