//! `GtkIMMulticontext` glue (renderer spec section 9.3): pre-edit text with
//! caret and highlighted segment from the IM's attribute list.
//!
//! Highlight rule (our choice; IMs differ): the first range with a
//! background colour (ibus and fcitx5 mark the segment being converted that
//! way), else the first range underlined with anything other than a single
//! line (some IMs use a double or error underline for it). The caret
//! arrives in characters and is converted to bytes.

use crabitty_core::ImeEvent;
use gtk4::glib::translate::IntoGlib;
use gtk4::pango;
use gtk4::prelude::*;

use super::keys::char_to_byte_offset;

/// A byte range of the pre-edit to highlight, from its attributes.
pub(crate) fn highlight_range(attrs: &pango::AttrList, len: usize) -> Option<(usize, usize)> {
    let all = attrs.attributes();
    let clamp = |a: &pango::Attribute| {
        let start = (a.start_index() as usize).min(len);
        let end = (a.end_index() as usize).min(len);
        (start < end).then_some((start, end))
    };
    let background = all
        .iter()
        .filter(|a| a.type_() == pango::AttrType::Background)
        .find_map(clamp);
    background.or_else(|| {
        let single = pango::Underline::Single.into_glib();
        let none = pango::Underline::None.into_glib();
        all.iter()
            .filter(|a| a.type_() == pango::AttrType::Underline)
            .filter(|a| {
                a.downcast_ref::<pango::AttrInt>()
                    .is_some_and(|i| i.value() != single && i.value() != none)
            })
            .find_map(clamp)
    })
}

/// The current pre-edit as a core event.
pub(crate) fn preedit_event(im: &impl IsA<gtk4::IMContext>) -> ImeEvent {
    let (text, attrs, cursor) = im.preedit_string();
    let text = text.to_string();
    let caret = usize::try_from(cursor)
        .ok()
        .map(|c| char_to_byte_offset(&text, c));
    let highlight = highlight_range(&attrs, text.len());
    ImeEvent::Preedit {
        text,
        caret,
        highlight,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(attr: impl Into<pango::Attribute>, start: u32, end: u32) -> pango::AttrList {
        let mut a: pango::Attribute = attr.into();
        a.set_start_index(start);
        a.set_end_index(end);
        let list = pango::AttrList::new();
        list.insert(a);
        list
    }

    #[test]
    fn background_marks_the_segment() {
        let list = with(pango::AttrColor::new_background(0, 0, 0xffff), 3, 9);
        assert_eq!(highlight_range(&list, 12), Some((3, 9)));
        // Clamped to the text.
        assert_eq!(highlight_range(&list, 6), Some((3, 6)));
        assert_eq!(highlight_range(&list, 2), None);
    }

    #[test]
    fn only_non_single_underlines_count() {
        let single = with(
            pango::AttrInt::new_underline(pango::Underline::Single),
            0,
            6,
        );
        assert_eq!(highlight_range(&single, 6), None);
        let double = with(
            pango::AttrInt::new_underline(pango::Underline::Double),
            0,
            3,
        );
        assert_eq!(highlight_range(&double, 6), Some((0, 3)));
        assert_eq!(highlight_range(&pango::AttrList::new(), 6), None);
    }
}
