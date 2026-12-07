//! Module: mirante::dialogs
//! Purpose: The few dialogs every part of the window shares: file choosers,
//! questions and errors.
//! Created: 2026-11-16
//! Architecture: Every dialog is modal and runs to completion, so callers get
//! their answer back directly and nothing has to be kept alive afterwards.

use crate::i18n::{self, tr};
use gtk::prelude::*;
use mirante_core::Quality;
use std::path::PathBuf;

const SPACING: i32 = 12;
const SCALE_WIDTH: i32 = 280;
/// The level offered before the user has chosen one.
pub const DEFAULT_LOSSY: u8 = 90;

/// A named filter of glob patterns and MIME types.
pub fn filter(name: &str, patterns: &[String], mime_types: &[&str]) -> gtk::FileFilter {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(tr(name)));
    patterns.iter().for_each(|pattern| filter.add_pattern(pattern));
    mime_types.iter().for_each(|mime| filter.add_mime_type(mime));
    filter
}

/// Shows a modal file chooser; `chosen` runs with the picked path. GTK's own
/// dialog is used because the native one ignores clicks over a modal parent.
pub fn choose_file(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    action: gtk::FileChooserAction,
    accept: &str,
    setup: impl FnOnce(&gtk::FileChooserDialog),
    chosen: impl FnOnce(PathBuf),
) {
    let dialog = gtk::FileChooserDialog::with_buttons(
        Some(tr(title)),
        Some(parent),
        action,
        &[(tr("Cancel"), gtk::ResponseType::Cancel), (tr(accept), gtk::ResponseType::Accept)],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    if let Some(button) = dialog.widget_for_response(gtk::ResponseType::Accept) {
        button.style_context().add_class("suggested-action");
    }
    setup(&dialog);
    let response = dialog.run();
    let path = dialog.filename();
    // Closing takes effect later; hiding now keeps the chooser from lingering
    // behind a dialog that `chosen` opens.
    dialog.hide();
    dialog.close();
    if let (gtk::ResponseType::Accept, Some(path)) = (response, path) {
        chosen(path);
    }
}

/// Asks a question with the given (label, response) buttons; the last is the default.
pub fn ask(
    parent: &impl IsA<gtk::Window>,
    question: &str,
    detail: &str,
    buttons: &[(&str, gtk::ResponseType)],
) -> gtk::ResponseType {
    let dialog = gtk::MessageDialog::new(
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Question,
        gtk::ButtonsType::None,
        question,
    );
    if !detail.is_empty() {
        dialog.set_secondary_text(Some(detail));
    }
    for (label, response) in buttons {
        dialog.add_button(label, *response);
    }
    if let Some((_, response)) = buttons.last() {
        dialog.set_default_response(*response);
    }
    i18n::localize(&dialog);
    let answer = dialog.run();
    dialog.close();
    answer
}

/// Asks for the quality to write a format that offers the choice; None when
/// cancelled. `title` names the format.
pub fn choose_quality(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    initial: Quality,
) -> Option<Quality> {
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[(tr("Cancel"), gtk::ResponseType::Cancel), (tr("Export"), gtk::ResponseType::Accept)],
    );
    dialog.set_default_response(gtk::ResponseType::Accept);
    if let Some(button) = dialog.widget_for_response(gtk::ResponseType::Accept) {
        button.style_context().add_class("suggested-action");
    }
    let content = gtk::Box::new(gtk::Orientation::Vertical, SPACING);
    content.set_border_width(SPACING as u32);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, SPACING);
    let label = gtk::Label::new(Some(tr("Quality")));
    let scale =
        gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, f64::from(Quality::MAX), 1.0);
    scale.set_digits(0);
    scale.set_value_pos(gtk::PositionType::Right);
    scale.set_size_request(SCALE_WIDTH, -1);
    scale.set_hexpand(true);
    row.pack_start(&label, false, false, 0);
    row.pack_start(&scale, true, true, 0);
    let lossless = gtk::CheckButton::with_label(tr("Lossless"));
    content.pack_start(&row, false, false, 0);
    content.pack_start(&lossless, false, false, 0);
    dialog.content_area().add(&content);

    let (level, is_lossless) = match initial {
        Quality::Lossy(level) => (level, false),
        Quality::Lossless => (DEFAULT_LOSSY, true),
    };
    scale.set_value(f64::from(level));
    lossless.set_active(is_lossless);
    row.set_sensitive(!is_lossless);
    let lossy_row = row.clone();
    lossless.connect_toggled(move |check| lossy_row.set_sensitive(!check.is_active()));

    dialog.show_all();
    let response = dialog.run();
    let chosen = if lossless.is_active() {
        Quality::Lossless
    } else {
        Quality::Lossy(scale.value().round() as u8)
    };
    dialog.close();
    (response == gtk::ResponseType::Accept).then_some(chosen)
}

pub fn error(parent: &impl IsA<gtk::Window>, title: &str, detail: &str) {
    let dialog = gtk::MessageDialog::new(
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Error,
        gtk::ButtonsType::Close,
        title,
    );
    dialog.set_secondary_text(Some(detail));
    i18n::localize(&dialog);
    dialog.run();
    dialog.close();
}
