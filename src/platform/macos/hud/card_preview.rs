use std::cell::OnceCell;

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_app_kit::{NSColor, NSView};
use objc2_foundation::{MainThreadMarker, NSOperationQueue, NSPoint, NSRect, NSSize};

use crate::hud::state::{ClipboardItem, ItemKind};
use crate::platform::macos::objc_utils::{self, rgba};

const THUMB_MAX: f64 = 32.0;

thread_local! {
    static THUMB_QUEUE: OnceCell<Retained<NSOperationQueue>> = const { OnceCell::new() };
}

pub fn cancel_thumbnails() {
    THUMB_QUEUE.with(|queue| {
        if let Some(queue) = queue.get() {
            queue.cancelAllOperations();
        }
    });
}

pub fn create_image_view(mtm: MainThreadMarker) -> Retained<NSView> {
    let fallback =
        || objc_utils::view_with_frame(mtm, NSRect::new(NSPoint::ZERO, NSSize::new(100.0, 100.0)));
    unsafe {
        let Some(cls) = AnyClass::get(c"NSImageView") else {
            return fallback();
        };
        let alloc: *mut AnyObject = msg_send![cls, alloc];
        let inst: *mut AnyObject =
            msg_send![alloc, initWithFrame: NSRect::new(NSPoint::ZERO, NSSize::new(100.0, 100.0))];
        if inst.is_null() {
            return fallback();
        }
        let _: () = msg_send![inst, setImageScaling: 3_usize];
        let _: () = msg_send![inst, setImageAlignment: 0_usize];
        let _: () = msg_send![inst, setHidden: true];
        Retained::from_raw(inst)
            .map(|r| Retained::cast_unchecked(r))
            .unwrap_or_else(fallback)
    }
}

pub fn configure_preview(view: &NSView, item: &ClipboardItem) {
    match &item.kind {
        ItemKind::Color(hex) => set_color(view, hex),
        ItemKind::Image => {
            render_async(view, item);
        }
        ItemKind::Text => {}
        _ => set_file_icon(view, &item.content),
    }
}

fn set_color(view: &NSView, hex: &str) {
    let Some(color) = parse_hex(hex) else { return };
    unsafe {
        let sz: NSSize = msg_send![view, frame];
        let sz = NSSize::new(sz.width, sz.height);
        let alloc: *mut AnyObject = msg_send![AnyClass::get(c"NSImage").unwrap(), alloc];
        let raw: *mut AnyObject = msg_send![alloc, initWithSize: sz];
        let Some(img) = Retained::from_raw(raw) else {
            return;
        };
        let _: () = msg_send![&*img, lockFocus];
        let _: () = msg_send![&*color, set];
        let bp: *mut AnyObject = msg_send![AnyClass::get(c"NSBezierPath").unwrap(), bezierPathWithRect: NSRect::new(NSPoint::ZERO, sz)];
        let _: () = msg_send![bp, fill];
        let _: () = msg_send![&*img, unlockFocus];
        let _: () = msg_send![view, setImage: &*img];
    }
}

fn set_file_icon(view: &NSView, path: &str) {
    if path.is_empty() {
        return;
    }
    unsafe {
        let ws: *mut AnyObject = msg_send![AnyClass::get(c"NSWorkspace").unwrap(), sharedWorkspace];
        let ns = objc2_foundation::NSString::from_str(path);
        let icon: *mut AnyObject = msg_send![ws, iconForFile: &*ns];
        if !icon.is_null() {
            let _: () = msg_send![view, setImage: icon];
        }
    }
}

fn render_async(view: &NSView, item: &ClipboardItem) {
    let path = item.blob_path.as_ref().unwrap_or(&item.content).clone();
    let view = unsafe { Retained::retain(view as *const NSView as *mut NSView) }.unwrap();
    let queue = THUMB_QUEUE.with(|queue| {
        queue
            .get_or_init(|| {
                let queue = NSOperationQueue::new();
                queue.setMaxConcurrentOperationCount(3);
                queue
            })
            .clone()
    });
    let operation = RcBlock::new(move || {
        let image = objc2::rc::autoreleasepool(|_| load_thumbnail(&path));
        let view = view.clone();
        let completion = RcBlock::new(move || {
            let Some(image) = image.as_ref() else { return };
            unsafe {
                let _: () = msg_send![&*view, setImage: &**image];
            }
        });
        unsafe {
            NSOperationQueue::mainQueue().addOperationWithBlock(&completion);
        }
    });
    unsafe {
        queue.addOperationWithBlock(&operation);
    }
}

fn load_thumbnail(path: &str) -> Option<Retained<AnyObject>> {
    let bytes = std::fs::read(path).ok()?;
    unsafe {
        let data: *mut AnyObject = msg_send![AnyClass::get(c"NSData").unwrap(), dataWithBytes: bytes.as_ptr(), length: bytes.len()];
        let raw: *mut AnyObject = msg_send![AnyClass::get(c"NSImage").unwrap(), alloc];
        let src: Retained<AnyObject> = Retained::from_raw(msg_send![raw, initWithData: data])?;
        let ss: NSSize = msg_send![&*src, size];
        let s = (THUMB_MAX / ss.width.max(1.0))
            .min(THUMB_MAX / ss.height.max(1.0))
            .min(1.0);
        let ts = NSSize::new(ss.width * s, ss.height * s);
        let alloc: *mut AnyObject = msg_send![AnyClass::get(c"NSImage").unwrap(), alloc];
        let raw: *mut AnyObject = msg_send![alloc, initWithSize: ts];
        let thumb = Retained::from_raw(raw)?;
        let _: () = msg_send![&*thumb, lockFocus];
        let _: () = msg_send![&*src, drawInRect: NSRect::new(NSPoint::ZERO, ts)];
        let _: () = msg_send![&*thumb, unlockFocus];
        Some(thumb)
    }
}

fn parse_hex(hex: &str) -> Option<Retained<NSColor>> {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 && h.len() != 8 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    let (r, g, b, a) = if h.len() == 6 {
        (
            ((v >> 16) & 0xFF) as f64 / 255.0,
            ((v >> 8) & 0xFF) as f64 / 255.0,
            (v & 0xFF) as f64 / 255.0,
            1.0,
        )
    } else {
        (
            ((v >> 24) & 0xFF) as f64 / 255.0,
            ((v >> 16) & 0xFF) as f64 / 255.0,
            ((v >> 8) & 0xFF) as f64 / 255.0,
            (v & 0xFF) as f64 / 255.0,
        )
    };
    Some(rgba(r, g, b, a))
}
