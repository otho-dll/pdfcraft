//! PdfCraft as a view inside another program's window (Amber's PDF tab).
//!
//! The host owns the window, the theme, the fonts, the menus and the toolbar; PdfCraft draws the pages, its side
//! panels and its dialogs in the area it is given. One embedded app shows one document: a document it would open in
//! another tab (an attachment, extracted pages, a combined file) goes to the host as a [`HostRequest`], and so does
//! what only the host can do (saving in its own order, printing, closing the tab).
//!
//! Several embedded apps can be in one window, so each has a [`WindowKey`] of its own for its shell and its notices.

use std::sync::Arc;

use craft::host::{Host, Wake};
use craft::menu::CommandRef;
use craft::platform::clipboard::Clipboard;
use craft::platform::open::FileIntake;
use craft::platform::watch::FileWatch;
use craft::ui::runtime::commands::{FireSource, fire};
use craft::ui::runtime::env::{RootEnv, WindowKey};
use craft::ui::runtime::frame::{FrameInput, FrameOutput};
use pdfcraft_engine::commands as engine;
use pdfcraft_engine::{DocId, print};

use crate::canvas::Fit;
use crate::{Mode, PdfCraftApp, QuickTool, menus};

/// What an embedded app asks its host to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostRequest {
    /// Choose a file to open.
    Open,
    /// Open this file in a view of its own.
    OpenFile(String),
    /// Show this new, unsaved document in a view of its own: the name it would have and its bytes.
    NewDocument {
        name: String,
        bytes: Vec<u8>,
    },
    Save,
    Close,
    Print,
    /// The search over commands (the command palette).
    SearchCommands,
}

/// The state of an app that is embedded.
pub(crate) struct Embedding {
    pub(crate) key: WindowKey,
    requests: Vec<HostRequest>,
    /// The document this view is for; every other one goes to the host.
    document: Option<DocId>,
    /// Every frame panics: the message, and nothing is drawn any more.
    pub(crate) failed: Option<String>,
}

/// Commands about windows, tabs, updates and the look of the whole program, which the host decides, and those that
/// need two documents in one window. The host's own menus leave them out, and their shortcuts do nothing.
const NOT_EMBEDDED: &[&str] = &[
    "app.quit",
    "app.theme",
    "create.blank",
    "doc.compare",
    "file.clear_recent",
    "file.close_all",
    "file.no_recent",
    "file.open_recent",
    "file.pin_folder",
    "file.rename",
    "file.reopen_closed",
    "home.unpin_tool",
    "ui.dock.reset",
    "view.full_screen",
    "view.full_screen_with_menu_bar",
    "view.next_tab",
    "view.previous_tab",
    "view.rail.in_rail",
    "view.rail.left",
    "view.rail.right",
    "view.rail.top",
    "view.read_mode",
    "view.split",
    "view.theme",
    "view.theme.dark",
    "view.theme.light",
    "view.theme.system",
    "window.document",
];

/// Whether an embedded app leaves command `id` out.
pub(crate) fn left_out(id: &str) -> bool {
    NOT_EMBEDDED.contains(&id) || (id.starts_with("help.") && !matches!(id, "help.about" | "help.shortcuts"))
}

/// The host's request that command `id` stands for.
fn request_of(id: &str) -> Option<HostRequest> {
    Some(match id {
        "file.open" | "create.file" => HostRequest::Open,
        "file.save" => HostRequest::Save,
        "file.close" => HostRequest::Close,
        "print.dialog" => HostRequest::Print,
        "view.palette" => HostRequest::SearchCommands,
        _ => return None,
    })
}

/// A command the host can offer in its menus and its command search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbedCommand {
    pub id: &'static str,
    /// The label in the interface language.
    pub label: String,
    /// Where the menu bar has it (`Edit`, `Pages`); empty when no menu has it.
    pub menu: &'static str,
    pub shortcut: Option<String>,
    pub enabled: bool,
    /// The state of a toggle or a choice.
    pub checked: Option<bool>,
}

/// What a toolbar shows about the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerState {
    /// The current page, from 1.
    pub page: usize,
    pub pages: usize,
    pub zoom: u32,
    pub fit: Fit,
    /// The command of the tool in use; empty for a tool that has none.
    pub tool: &'static str,
    pub can_undo: bool,
    pub can_redo: bool,
    pub find_open: bool,
}

/// The pages a host's print dialog chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrintPages {
    All,
    Current,
    /// As typed: `1-3, 5` or the document's own page labels.
    Range(String),
}

/// How a save the host asked for ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// PdfCraft asks something first (where to save a redacted copy, whether to lock a signature) and saves once it
    /// is answered; or the save failed and a notice says why.
    Waiting,
}

impl PdfCraftApp {
    /// An app that is a view inside a host's window; `key` names it among the host's views and `preferences` are the
    /// user's ([`Self::settings_snapshot`] gives them back). Fonts, the window's title and size, updates and the watch
    /// on the file stay the host's; there is no autosave, and the side panels start closed.
    pub fn for_host_window(ctx: &egui::Context, key: &str, preferences: &crate::settings::PdfCraftSettings) -> Self {
        let wake = {
            let ctx = ctx.clone();
            Wake::new(move || ctx.request_repaint())
        };
        let (files, panels) = craft::dialogs::service::FileService::new(wake.clone());
        let host = Host::builder(crate::APP_INFO).files(Arc::new(files)).i18n(crate::i18n::host_catalogs()).build();
        let services = crate::AppServices::new(
            wake.clone(),
            Clipboard::new(craft::platform::clipboard::SystemClipboard::new()),
            None,
            None,
            FileIntake::new(wake.clone()).0,
            FileWatch::new(wake.clone()),
        );
        let mut app = Self::with_host(Arc::new(host), services);
        app.file_panels = Some(panels);
        app.apply_settings(preferences);
        app.embed(key, wake);
        app
    }

    fn embed(&mut self, key: &str, wake: Wake) {
        let key = WindowKey::new(key.to_owned());
        self.notices = craft::ui::notices::NoticeCenter::new().window(key.clone()).wake(wake);
        self.embedding = Some(Embedding { key, requests: Vec::new(), document: None, failed: None });
        self.embedded = true;
        self.reload_changed_files = false;
        self.reopen_last_session = false;
        self.mode = Mode::AllTools;
        self.default_mode = Mode::AllTools;
        self.rail_controls_top = false;
        self.set_left_open(false);
        self.set_right(None);
        self.right_panel_closed = true;
        self.comments_panel_closed = true;
    }

    /// Opens `bytes` as the view's document. A document with a password asks for it in the view: until it is given,
    /// [`Self::embedded_document`] is `None`.
    pub fn open_embedded(&mut self, ctx: &egui::Context, name: &str, path: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.open_bytes(ctx, name, Some(path.to_owned()), bytes)?;
        self.portfolio_initial = None;
        self.adopt_document();
        Ok(())
    }

    /// Replaces the document with `bytes`, keeping the reader's place; unsaved changes are lost.
    pub fn reload_embedded(&mut self, ctx: &egui::Context, bytes: Vec<u8>) -> Result<(), String> {
        let id = self.embedded_document().ok_or("no document is open")?;
        let i = self.views.iter().position(|v| v.id == id).ok_or("no document is open")?;
        let bytes = Arc::new(bytes);
        // Checked first: a version that can't be opened leaves the document as it was, and the host says so.
        self.session.reload(id, bytes).map_err(|e| e.to_string())?;
        self.after_reload(ctx, i, id);
        Ok(())
    }

    /// The document of this view, once it is open.
    pub fn embedded_document(&self) -> Option<DocId> {
        let id = self.embedding.as_ref()?.document?;
        self.views.iter().any(|v| v.id == id).then_some(id)
    }

    /// The password question is open, or its answer is being tried.
    pub fn waits_for_password(&self) -> bool {
        self.password_prompt.is_some() || !self.pending_opens.is_empty()
    }

    /// Why the app stopped drawing, when it did.
    pub fn embed_failure(&self) -> Option<&str> {
        self.embedding.as_ref()?.failed.as_deref()
    }

    /// The requests since the last call.
    pub fn take_host_requests(&mut self) -> Vec<HostRequest> {
        self.embedding.as_mut().map(|e| std::mem::take(&mut e.requests)).unwrap_or_default()
    }

    /// Asks the host, when there is one. `false`: the app runs its own window and does it itself.
    pub(crate) fn ask_host(&mut self, request: HostRequest) -> bool {
        let Some(embedding) = self.embedding.as_mut() else { return false };
        if !embedding.requests.contains(&request) {
            embedding.requests.push(request);
        }
        true
    }

    /// Hands command `id` to the host, or drops it when an embedded app leaves it out. `false`: the app runs it.
    pub(crate) fn host_takes(&mut self, id: &str) -> bool {
        self.embedding.is_some() && (left_out(id) || request_of(id).is_some_and(|request| self.ask_host(request)))
    }

    /// The runtime's frame, for the host's active view: runs what was fired and answers with this app's commands and
    /// services. The host sets the theme on the root values.
    pub fn frame_input(&mut self, ctx: &egui::Context, output: &FrameOutput) -> FrameInput {
        self.frame_from(ctx, output)
    }

    /// Root values of an embedded app: what its dialogs and tabs look like. Scale, sizes and density are the
    /// window's, so the host's.
    pub(crate) fn embedded_root(&self) -> RootEnv {
        let mut root = RootEnv::new();
        root.values
            .set(craft::ui::patterns::form_dialogs::DialogLayout(craft::ui::patterns::form_dialogs::ParamLayout::Document))
            .set(craft::ui::controls::disclosure::DropdownArrow::Triangle)
            .set(craft::ui::sections::DialogButtonLook::Quiet)
            .set(craft::pages::ui::PageInsets::Theme)
            .set(craft::review::ui::thread::NoteReplyLook::Flat);
        root
    }

    /// A frame's work before drawing: the background jobs' results and queued edits.
    pub fn embedded_logic(&mut self, ctx: &egui::Context) {
        if self.embed_failure().is_some() {
            return;
        }
        self.begin_logic();
        self.guarded_frame(ctx, |app| app.logic_unguarded(ctx));
        self.settle_embedded();
    }

    /// Draws the view in `ui`.
    pub fn embedded_ui(&mut self, ui: &mut egui::Ui) {
        if self.embed_failure().is_some() {
            return;
        }
        self.begin_ui();
        let ctx = ui.ctx().clone();
        self.guarded_frame(&ctx, |app| app.ui_unguarded(ui));
        self.end_ui();
        self.settle_embedded();
    }

    /// The file panels the app asks through and the dialogs they answer to: the host shows them over its window with
    /// `FilePanels::pump_with` once a frame.
    pub fn file_panels(&mut self) -> Option<(&mut craft::dialogs::service::FilePanels, &mut craft::ui::dialog::DialogHost)> {
        self.file_panels.as_mut().map(|panels| (panels, &mut self.dialogs))
    }

    /// The first document that opened is the view's own.
    fn adopt_document(&mut self) {
        let first = self.views.first().map(|v| v.id);
        if let Some(embedding) = self.embedding.as_mut()
            && embedding.document.is_none()
        {
            embedding.document = first;
        }
    }

    /// After each part of a frame: one document in the view, everything else handed to the host.
    fn settle_embedded(&mut self) {
        self.adopt_document();
        let Some(own) = self.embedding.as_ref().and_then(|e| e.document) else { return };
        while let Some(i) = self.views.iter().position(|v| v.id != own) {
            let id = self.views[i].id;
            let from_attachment = self.attachment_tabs.contains(&id);
            let request = self.session.get(id).map(|doc| match &doc.path {
                Some(path) if !from_attachment => HostRequest::OpenFile(path.clone()),
                _ => {
                    let bytes = self.session.save_bytes(id).unwrap_or_else(|_| doc.file_bytes());
                    HostRequest::NewDocument { name: doc.name.clone(), bytes: bytes.to_vec() }
                }
            });
            if let Some(request) = request {
                self.ask_host(request);
            }
            self.close_tab(i);
        }
        // Home has no place in the view: without Combine files, the document shows.
        if self.active.is_none() && !self.combine_showing() && !self.views.is_empty() {
            self.active = Some(0);
        }
    }

    /// Runs command `id` as a menu row does (at the start of the next frame), or opens or closes the side panel
    /// `panel:<name>`.
    pub fn run_embedded(&mut self, ctx: &egui::Context, id: &str) {
        match id.strip_prefix("panel:") {
            Some(name) => {
                if let Some(&(panel, ..)) = menus::PANELS.iter().find(|(_, key, _)| *key == name) {
                    let open = self.right() == Some(panel);
                    self.choose_right_panel((!open).then_some(panel));
                }
            }
            None => {
                fire(ctx, CommandRef::new(id), FireSource::Menu);
            }
        }
    }

    /// Whether the side panel named as in [`Self::run_embedded`]'s `panel:<name>` is open.
    pub fn panel_open(&self, name: &str) -> bool {
        menus::PANELS.iter().any(|(panel, key, _)| *key == name && self.right() == Some(*panel))
    }

    /// The commands an embedded app has, in registry order.
    pub fn embed_commands(&self, ctx: &egui::Context) -> Vec<EmbedCommand> {
        engine::COMMANDS.iter().filter(|spec| !left_out(spec.id)).map(|spec| self.embed_command_of(ctx, spec)).collect()
    }

    /// Command `id` as the host lists it; `None` when an embedded app has no such command.
    pub fn embed_command(&self, ctx: &egui::Context, id: &str) -> Option<EmbedCommand> {
        engine::command(id).filter(|spec| !left_out(spec.id)).map(|spec| self.embed_command_of(ctx, spec))
    }

    fn embed_command_of(&self, ctx: &egui::Context, spec: &engine::CommandSpec) -> EmbedCommand {
        let state = crate::commands::catalog::state(self, ctx, spec.id);
        EmbedCommand {
            id: spec.id,
            label: tl!(spec.label).to_string(),
            menu: spec.menu.unwrap_or_default(),
            shortcut: crate::commands::chord_label(ctx, spec.id),
            enabled: state.0 && !self.modal_open(),
            checked: state.1,
        }
    }

    /// What the toolbar shows; `None` without a document.
    pub fn viewer_state(&self) -> Option<ViewerState> {
        let id = self.embedded_document()?;
        let view = self.views.iter().find(|v| v.id == id)?;
        let enabled = |id: &str| engine::command(id).is_some_and(|spec| self.command_enabled(spec));
        let tool = match self.quick_tool {
            QuickTool::Select => "view.select_tool",
            QuickTool::Hand => "view.hand_tool",
            QuickTool::AddText => "edit.text",
            QuickTool::EditText => "edit.edit_text",
            QuickTool::Comment(tool) => {
                engine::COMMANDS.iter().find(|spec| crate::comments::CommentTool::from_command(spec.id) == Some(tool)).map_or("", |spec| spec.id)
            }
            _ => "",
        };
        Some(ViewerState {
            page: view.current() + 1,
            pages: view.page_count(),
            zoom: (view.zoom() * 100.0).round().max(1.0) as u32,
            fit: view.fit(),
            tool,
            can_undo: enabled("edit.undo"),
            can_redo: enabled("edit.redo"),
            find_open: view.find.is_some(),
        })
    }

    /// Shows page `page` (from 1); a page past the end shows the last one.
    pub fn show_page(&mut self, page: usize) {
        if let Some(view) = self.embedded_document().and_then(|id| self.views.iter_mut().find(|v| v.id == id)) {
            view.organize = false;
            view.go_to_page(page.saturating_sub(1));
        }
    }

    /// Sets the zoom in percent, which ends a fit.
    pub fn set_zoom_percent(&mut self, percent: u32) {
        if let Some(view) = self.embedded_document().and_then(|id| self.views.iter_mut().find(|v| v.id == id)) {
            view.view.fit = Fit::None;
            view.view.zoom = f64::from(percent.max(1)) / 100.0;
        }
    }

    /// The document has work that closing the view would lose.
    pub fn embedded_dirty(&self) -> bool {
        let Some(id) = self.embedded_document() else { return false };
        self.views.iter().position(|v| v.id == id).is_some_and(|i| self.has_unsaved_work(i))
    }

    /// Saves to the document's file. `over_disk`: the host has asked about a version changed on disk, so this one is
    /// written over it without asking again.
    pub fn save_embedded(&mut self, ctx: &egui::Context, over_disk: bool) -> SaveOutcome {
        let Some(id) = self.embedded_document() else { return SaveOutcome::Saved };
        if over_disk && let Some(path) = self.document_path() {
            self.watch.known_now(id, &path);
        }
        let Some(i) = self.views.iter().position(|v| v.id == id) else { return SaveOutcome::Saved };
        if self.save_view(ctx, i, crate::SaveTarget::InPlace) { SaveOutcome::Saved } else { SaveOutcome::Waiting }
    }

    /// The file the document is saved to.
    pub fn document_path(&self) -> Option<std::path::PathBuf> {
        self.session.get(self.embedded_document()?)?.path.clone().map(Into::into)
    }

    /// The host moved or renamed the document's file: it is saved there from now on.
    pub fn set_document_path(&mut self, path: &std::path::Path) {
        if let Some(id) = self.embedded_document() {
            self.session.set_path(id, path);
            self.watch.known_now(id, path);
        }
    }

    /// The document's bytes as a save would write them, with what is typed in it.
    pub fn embedded_bytes(&mut self, ctx: &egui::Context) -> Result<Vec<u8>, String> {
        let id = self.embedded_document().ok_or("no document is open")?;
        if !self.commit_typing_in(ctx, id) {
            return Err(tl!("A form field has text that can't be kept yet.").to_string());
        }
        self.session.save_bytes(id).map(|bytes| bytes.to_vec()).map_err(|e| e.to_string())
    }

    /// The print-ready PDF of `pages`, fitted to the paper, with comments and form fields.
    pub fn print_bytes(&mut self, ctx: &egui::Context, pages: PrintPages) -> Result<Vec<u8>, String> {
        let id = self.embedded_document().ok_or("no document is open")?;
        if !self.commit_typing_in(ctx, id) {
            return Err(tl!("A form field has text that can't be kept yet.").to_string());
        }
        let doc = self.session.get(id).ok_or("no document is open")?;
        let labels: Vec<String> = doc.info.pages.iter().map(|p| p.label.clone()).collect();
        let current = self.views.iter().find(|v| v.id == id).map_or(0, crate::DocView::current);
        let (which, range) = match pages {
            PrintPages::All => (crate::PrintWhich::All, String::new()),
            PrintPages::Current => (crate::PrintWhich::Current, String::new()),
            PrintPages::Range(range) => (crate::PrintWhich::Range, range),
        };
        let draft = crate::PrintDraft { which, range, current_page: current, ..Default::default() };
        let settings: print::Settings = draft.settings(labels.len(), &labels)?;
        self.session.print_pdf(id, &settings).map_err(|e| e.to_string())
    }
}
