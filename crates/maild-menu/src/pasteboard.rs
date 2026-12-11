//! macOS secure pasteboard writer for one-time verification codes.
//!
//! Writes `NSPasteboardTypeString` together with `org.nspasteboard.TransientType` and
//! `org.nspasteboard.ConcealedType` atomically in a single `NSPasteboardItem` commit so
//! clipboard history managers do not persist or index OTP codes.

use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSString};

pub(crate) const TRANSIENT_TYPE: &str = "org.nspasteboard.TransientType";
pub(crate) const CONCEALED_TYPE: &str = "org.nspasteboard.ConcealedType";

/// Copy `code` to the system general pasteboard with transient + concealed markers.
pub(crate) fn copy_transient_concealed(code: &str) -> bool {
    let pasteboard = NSPasteboard::generalPasteboard();
    write_transient_concealed(&pasteboard, code)
}

fn write_transient_concealed(pasteboard: &NSPasteboard, code: &str) -> bool {
    objc2::rc::autoreleasepool(|_| {
        pasteboard.clearContents();
        let item = NSPasteboardItem::new();
        // SAFETY: `NSPasteboardTypeString` is a valid AppKit global constant.
        let string_type = unsafe { NSPasteboardTypeString };
        let empty_marker = NSData::new();
        let ok_str = item.setString_forType(&NSString::from_str(code), string_type);
        let ok_transient = item.setData_forType(&empty_marker, &NSString::from_str(TRANSIENT_TYPE));
        let ok_concealed = item.setData_forType(&empty_marker, &NSString::from_str(CONCEALED_TYPE));
        if !(ok_str && ok_transient && ok_concealed) {
            return false;
        }
        let writable: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*item);
        let objects = NSArray::from_slice(&[writable]);
        pasteboard.writeObjects(&objects)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_pasteboard_sets_string_transient_and_concealed_types() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        assert!(write_transient_concealed(&pasteboard, "482910"));

        // SAFETY: `NSPasteboardTypeString` is a valid AppKit global constant.
        let string_type = unsafe { NSPasteboardTypeString };
        let read_back = pasteboard
            .stringForType(string_type)
            .expect("pasteboard string should be readable");
        assert_eq!(read_back.to_string(), "482910");

        let types = pasteboard.types().expect("pasteboard types should exist");
        let type_names: Vec<String> = (0..types.count())
            .map(|i| types.objectAtIndex(i).to_string())
            .collect();
        assert!(
            type_names.iter().any(|t| t == &string_type.to_string()),
            "missing NSPasteboardTypeString in {type_names:?}"
        );
        assert!(
            type_names.iter().any(|t| t == TRANSIENT_TYPE),
            "missing TransientType in {type_names:?}"
        );
        assert!(
            type_names.iter().any(|t| t == CONCEALED_TYPE),
            "missing ConcealedType in {type_names:?}"
        );

        // Clean up the test pasteboard.
        // SAFETY: `releaseGlobally` is a valid void-returning NSPasteboard method.
        unsafe {
            let _: () = objc2::msg_send![&*pasteboard, releaseGlobally];
        }
    }
}
