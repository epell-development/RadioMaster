//! Work-zone panels: the left / right / lower-right panels of the main window, Additional windows
//! (real OS windows, as many as you like), and the tabs that can live in any of them.

use super::*;
use crate::items::ItemKind;
use crate::workzones::{aux_title, AuxWindow, Pane};
use eframe::egui::ViewportBuilder;

/// Per-panel state of a web tab.
#[derive(Default)]
pub(super) struct WebState {
    tab: Option<Tab>,
    entry: String,
    target: String,
}

impl App {
    /// Tab caption: web panels show the name the user gave them.
    pub(super) fn tab_name(&self, tab: Tab) -> String {
        match tab.web_index().and_then(|i| self.workzones.web.get(i)) {
            Some(w) => format!("🌐 {}", w.name),
            None => tr(tab.label()).to_string(),
        }
    }

    fn website_default(&self, tab: Tab) -> String {
        tab.web_index().and_then(|i| self.workzones.web.get(i)).map(|w| w.url.clone()).unwrap_or_default()
    }

    fn pane_tabs(&mut self, ui: &mut egui::Ui, pane: Pane) -> Option<Tab> {
        let pt = self.workzones.pane(pane).cloned()?;
        let mut change: Option<usize> = None;
        let mut close: Option<usize> = None;
        let mut move_to: Option<(usize, Pane)> = None;
        let mut add: Option<Tab> = None;
        let mut new_window: Option<usize> = None;
        let targets: Vec<Pane> = self.workzones.visible_panes().into_iter().filter(|p| *p != pane).collect();
        ui.horizontal(|ui| {
            icon_menu_button(ui, "➕", |ui| {
                for tab in Tab::PANEL {
                    if ui.add_enabled(!pt.tabs.contains(&tab), egui::Button::new(self.tab_name(tab))).clicked() {
                        add = Some(tab);
                        ui.close_menu();
                    }
                }
                ui.separator();
                for i in 0..self.workzones.web.len() {
                    let tab = Tab::web(i);
                    if ui.add_enabled(!pt.tabs.contains(&tab), egui::Button::new(self.tab_name(tab))).clicked() {
                        add = Some(tab);
                        ui.close_menu();
                    }
                }
                if self.workzones.web.len() < 64 && ui.button(tr("🌐 New web panel")).clicked() {
                    let n = self.workzones.web.len();
                    self.workzones.web.push(crate::workzones::WebSite { name: format!("Web {}", n + 1), url: String::new() });
                    add = Some(Tab::web(n));
                    ui.close_menu();
                }
            })
            .on_hover_text(tr("Add a tab to this panel"));
            if !matches!(pane, Pane::Aux(_))
                && !pt.tabs.is_empty()
                && icon_button(ui, "🗖")
                    .on_hover_text(tr("Pop this tab out into its own window, which you can move to another screen"))
                    .clicked()
            {
                new_window = Some(pt.active.min(pt.tabs.len() - 1));
            }
            egui::ScrollArea::horizontal().id_salt(("pane_tabs", pane.key())).show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (i, tab) in pt.tabs.iter().copied().enumerate() {
                        let r = ui.selectable_label(pt.active == i, self.tab_name(tab));
                        if r.clicked() {
                            change = Some(i);
                        }
                        r.context_menu(|ui| {
                            for to in &targets {
                                if ui.button(format!("Move to {}", to.label())).clicked() {
                                    move_to = Some((i, *to));
                                    ui.close_menu();
                                }
                            }
                            if ui.button(tr("Move to a new Additional window")).clicked() {
                                new_window = Some(i);
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui.button(tr("Close tab")).clicked() {
                                close = Some(i);
                                ui.close_menu();
                            }
                        });
                    }
                });
            });
        });
        let wz = &mut self.workzones;
        if let Some(t) = add {
            if let Some(p) = wz.pane_mut(pane) {
                p.add(t);
            }
        }
        if let Some(i) = change {
            if let Some(p) = wz.pane_mut(pane) {
                p.active = i;
            }
        }
        if let Some((i, to)) = move_to {
            wz.move_tab(pane, i, to);
        } else if let Some(i) = new_window {
            if let Some(t) = wz.pane_mut(pane).and_then(|p| p.remove(i)) {
                wz.new_aux(t);
            }
        } else if let Some(i) = close {
            if let Some(p) = wz.pane_mut(pane) {
                p.remove(i);
            }
        }
        ui.separator();
        self.workzones.pane(pane).and_then(|p| p.selected())
    }

    /// Whether the signed-in account may use a panel tab.
    pub(super) fn tab_allowed(&self, tab: Tab) -> bool {
        use crate::auth::tool;
        let p = &self.perm;
        match tab {
            Tab::Library => p.tool(tool::LIBRARY),
            Tab::Segment => p.tool(tool::NOTEPAD),
            Tab::FileExplorer => p.tool(tool::FILE_EXPLORER),
            Tab::SongRequests => p.tool(tool::SONG_REQUESTS),
            Tab::Carts => p.jingles,
            t if t.is_web() => p.tool(tool::WEB),
            _ => true,
        }
    }

    pub(super) fn pane_ui(&mut self, ui: &mut egui::Ui, pane: Pane, core: &mut Playout) {
        let selected = self.pane_tabs(ui, pane);
        if let Some(tab) = selected.filter(|t| !self.tab_allowed(*t)) {
            ui.vertical_centered(|ui| {
                ui.add_space(28.0);
                ui.label(RichText::new(format!("🔒 {}", self.tab_name(tab))).strong().color(GRAY));
                ui.label(
                    RichText::new(tr("Your account isn't allowed to use this. An administrator can change that in Users and permissions."))
                        .small()
                        .color(GRAY),
                );
            });
            return;
        }
        match selected {
            Some(tab) if tab.is_web() => self.web_pane(ui, pane, tab),
            Some(Tab::AuxPlaylist) => self.tab_aux_playlist(ui, pane, core),
            Some(Tab::Video) => self.tab_video(ui, core), // fills the panel
            Some(tab) => {
                // `both`: a wide tool scrolls sideways instead of pushing the panel wider
                egui::ScrollArea::both().id_salt(("pane", pane.key())).auto_shrink([false, false]).show(ui, |ui| match tab {
                    Tab::Library => self.tab_library(ui, core),
                    Tab::Carts => self.tab_carts(ui, core),
                    Tab::Clock => self.tab_clock(ui, core),
                    Tab::Segment => self.tab_segment(ui, core),
                    Tab::Queue => self.tab_queue(ui, core),
                    Tab::Search => self.tab_search(ui, core),
                    Tab::Statistics => self.tab_statistics(ui, core),
                    Tab::FileExplorer => self.tab_file_explorer(ui, pane.key(), core),
                    Tab::Log => self.tab_log(ui, core),
                    Tab::SongRequests => self.tab_song_requests(ui, core),
                    Tab::TrackInfo => self.tab_track_info(ui, core),
                    _ => {}
                });
            }
            None => {
                ui.vertical_centered(|ui| {
                    ui.add_space(28.0);
                    ui.label(RichText::new(tr("No tabs in this panel")).color(GRAY));
                    ui.label(tr("Click ➕ to add a tab."));
                });
            }
        }
    }

    pub(super) fn right_workspace(&mut self, ctx: &egui::Context, core: &mut Playout) {
        if self.workzones.panels < 2 {
            return;
        }
        let sw = ctx.screen_rect().width();
        let left = if self.workzones.show_left { self.left_w } else { 0.0 };
        let max_w = (sw - left - 380.0).clamp(260.0, (sw * 0.55).max(260.0));
        let three = self.workzones.panels >= 3;
        let range = 260.0..=max_w;
        let want = self.workzones.right_w.unwrap_or((sw * 0.30).clamp(300.0, 520.0));
        let id = egui::Id::new("workspace");
        let dragging = keep_panel_size(ctx, id, want, range.clone(), true);
        let r = egui::SidePanel::right(id).resizable(true).default_width(want.clamp(*range.start(), *range.end())).width_range(range).show(
            ctx,
            |ui| {
                if three {
                    let h = ui.available_height();
                    let range = 110.0..=(h - 130.0).max(120.0);
                    let bid = egui::Id::new("workspace_bottom");
                    let dragging = keep_panel_size(ui.ctx(), bid, h * self.workzones.split, range.clone(), false);
                    let b = egui::TopBottomPanel::bottom(bid)
                        .resizable(true)
                        .default_height((h * self.workzones.split).clamp(*range.start(), *range.end()))
                        .height_range(range)
                        .show_inside(ui, |ui| self.pane_ui(ui, Pane::Bottom, core));
                    if dragging && h > 0.0 {
                        self.workzones.split = (b.response.rect.height() / h).clamp(0.05, 0.95);
                    }
                }
                egui::CentralPanel::default().show_inside(ui, |ui| self.pane_ui(ui, Pane::Top, core));
            },
        );
        self.right_w = r.response.rect.width();
        if dragging {
            self.workzones.right_w = Some(self.right_w.round());
        }
    }

    pub(super) fn left_workspace(&mut self, ctx: &egui::Context, core: &mut Playout) {
        if !self.workzones.show_left {
            return;
        }
        let sw = ctx.screen_rect().width();
        let right = if self.workzones.panels >= 2 { self.right_w } else { 0.0 };
        let max_w = (sw - right - 380.0).clamp(190.0, (sw * 0.45).max(190.0));
        let range = 190.0..=max_w;
        let want = self.workzones.left_w.unwrap_or((sw * 0.22).clamp(240.0, 380.0));
        let id = egui::Id::new("studio_left");
        let dragging = keep_panel_size(ctx, id, want, range.clone(), true);
        let r = egui::SidePanel::left(id)
            .resizable(true)
            .default_width(want.clamp(*range.start(), *range.end()))
            .width_range(range)
            .show(ctx, |ui| self.pane_ui(ui, Pane::Left, core));
        self.left_w = r.response.rect.width();
        if dragging {
            self.workzones.left_w = Some(self.left_w.round());
        }
    }

    /// Hide a window's web views while any egui popup, menu or window overlaps them.
    pub(super) fn guard_web_views(&mut self, ctx: &egui::Context, window: &str, force: bool) {
        let mut covered = force || ctx.memory(|m| m.any_popup_open());
        if !covered {
            'outer: for r in self.browsers.rects(window) {
                let r = r.shrink(1.0);
                for ix in 0..=10 {
                    for iy in 0..=10 {
                        let p = egui::pos2(r.min.x + r.width() * ix as f32 / 10.0, r.min.y + r.height() * iy as f32 / 10.0);
                        if matches!(ctx.layer_id_at(p), Some(l) if l.order != egui::Order::Background) {
                            covered = true;
                            break 'outer;
                        }
                    }
                }
            }
        }
        if covered {
            self.browsers.block(window);
        }
    }

    /// Additional windows: each is a real OS window with its own tabbed panel.
    pub(super) fn aux_windows(&mut self, ctx: &egui::Context, core: &mut Playout) {
        let wins: Vec<AuxWindow> = self.workzones.aux.clone();
        let mut closed = vec![];
        for w in wins {
            let title = aux_title(w.id);
            // The builder must stay identical frame to frame: egui turns any change into a move/resize
            // command, so the window is placed once from the saved layout and then left alone.
            let (size0, pos0) = *self.aux_spawn.entry(w.id).or_insert((w.size.unwrap_or([520.0, 600.0]), w.pos));
            let mut builder =
                ViewportBuilder::default().with_title(title.clone()).with_inner_size(size0).with_min_inner_size([260.0, 200.0]);
            if let Some(icon) = self.icon.clone() {
                builder = builder.with_icon(icon);
            }
            if let Some(p) = pos0 {
                builder = builder.with_position(p);
            }
            let id = egui::ViewportId::from_hash_of(("aux_window", w.id));
            let pane = Pane::Aux(w.id);
            ctx.show_viewport_immediate(id, builder, |ctx, class| {
                if class == egui::ViewportClass::Embedded {
                    // this platform can't open extra windows: show it inside the main window instead
                    let mut open = true;
                    egui::Window::new(title.clone())
                        .id(egui::Id::new(("aux_embedded", w.id)))
                        .open(&mut open)
                        .default_size([420.0, 480.0])
                        .show(ctx, |ui| {
                            self.pane_ui(ui, pane, core);
                        });
                    if !open {
                        closed.push(w.id);
                    }
                    return;
                }
                if ctx.input(|i| i.pointer.any_pressed()) && !ctx.input(|i| i.focused) {
                    self.browsers.focus_parent(&title);
                }
                egui::CentralPanel::default().show(ctx, |ui| self.pane_ui(ui, pane, core));
                self.guard_web_views(ctx, &title, false);
                let (close, outer, inner) =
                    ctx.input(|i| (i.viewport().close_requested(), i.viewport().outer_rect, i.viewport().inner_rect));
                // remember where the user put it (rounded, so sub-pixel jitter doesn't count as a change)
                if let Some(a) = self.workzones.aux.iter_mut().find(|a| a.id == w.id) {
                    if let Some(r) = outer {
                        let p = [r.min.x.round(), r.min.y.round()];
                        if a.pos != Some(p) {
                            a.pos = Some(p);
                        }
                    }
                    if let Some(r) = inner {
                        let sz = [r.width().round(), r.height().round()];
                        if a.size != Some(sz) {
                            a.size = Some(sz);
                        }
                    }
                }
                if close {
                    closed.push(w.id);
                }
            });
        }
        for id in closed {
            self.aux_spawn.remove(&id);
            self.browsers.close_window(&aux_title(id));
            self.workzones.close_aux(id);
        }
    }

    // ------------------------------------------------------------------ web
    fn web_pane(&mut self, ui: &mut egui::Ui, pane: Pane, tab: Tab) {
        let key = pane.key();
        let window = pane.window_key();
        let default = self.website_default(tab);
        let st = self.web_state.entry(key.clone()).or_default();
        if st.tab != Some(tab) {
            st.entry = default.clone();
            st.target = default.clone();
            st.tab = Some(tab);
        }
        let mut navigate = false;
        let mut open_ext = false;
        let mut delete_web: Option<usize> = None;
        ui.horizontal(|ui| {
            if icon_button(ui, "◀").on_hover_text(tr("Back")).clicked() {
                self.browsers.back(&key);
            }
            if icon_button(ui, "▶").on_hover_text(tr("Forward")).clicked() {
                self.browsers.forward(&key);
            }
            if icon_button(ui, "⟳").on_hover_text(tr("Reload")).clicked() {
                self.browsers.reload(&key);
            }
            if icon_button(ui, "🏠").on_hover_text(tr("Home")).clicked() {
                if let Some(st) = self.web_state.get_mut(&key) {
                    st.entry = default.clone();
                }
                navigate = true;
            }
            if ui.button(tr("Go")).clicked() {
                navigate = true;
            }
            if icon_button(ui, "↗").on_hover_text(tr("Open in your browser")).clicked() {
                open_ext = true;
            }
        });
        let st = self.web_state.get_mut(&key).unwrap();
        let response = ui.add(egui::TextEdit::singleline(&mut st.entry).desired_width(f32::INFINITY));
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            navigate = true;
        }
        if navigate {
            let entered = st.entry.trim().to_string();
            // only web addresses (no javascript:, file: or local paths)
            if (entered.starts_with("https://") || entered.starts_with("http://"))
                && entered.split("//").nth(1).is_some_and(|host| !host.is_empty() && !host.starts_with('/'))
            {
                st.target = entered.clone();
                if let Some(w) = tab.web_index().and_then(|i| self.workzones.web.get_mut(i)) {
                    w.url = entered;
                }
            }
        }
        let target = self.web_state.get(&key).map(|s| s.target.clone()).unwrap_or_default();
        if open_ext && !target.is_empty() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(target.clone()));
        }
        ui.horizontal(|ui| {
            if let Some(w) = tab.web_index().and_then(|i| self.workzones.web.get_mut(i)) {
                ui.label(RichText::new(tr("Name")).small().color(GRAY));
                ui.add(egui::TextEdit::singleline(&mut w.name).desired_width(110.0)).on_hover_text(tr("Name shown on this tab"));
            }
            // delete this web panel (asks once)
            if let Some(i) = tab.web_index().filter(|_| self.workzones.web.len() > 1) {
                if super::delete_button(ui, ("web", i), tr("this web panel")) {
                    delete_web = Some(i);
                }
            }
        });
        if let Some(i) = delete_web {
            self.workzones.remove_web(i);
            self.web_state.remove(&key);
            return;
        }
        if target.trim().is_empty() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(tr("No web address set for this panel.")).color(GRAY));
                ui.label(RichText::new(tr("Type one above (https://…) and press Enter.")).small().color(GRAY));
            });
            return;
        }
        if let Some(err) = self.browsers.error(&key) {
            ui.colored_label(AMBER, format!("Web page can't be shown here: {err}"));
            if ui.button(tr("Open page in your browser ↗")).clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(target));
            }
            return;
        }
        let size = ui.available_size();
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        // the native web view is positioned over this rectangle once the frame is laid out
        let ppp = ui.ctx().pixels_per_point();
        self.browsers.mark(&key, &window, rect.intersect(ui.clip_rect()), ppp, &target);
    }

    // ---------------------------------------------------------- track info
    /// Last / on air / next with their details, plus notes the presenter keeps about each song and artist.
    /// The picture of the video file on air (a panel tab and View → Video).
    pub(super) fn tab_video(&mut self, ui: &mut egui::Ui, core: &mut Playout) {
        let st = &core.status;
        let path = core.on_air.as_ref().filter(|_| st.has_track).map(|t| t.path.clone());
        self.video.show(ui, path.as_deref(), st.pos, core.state == PlayState::Playing);
    }

    fn tab_track_info(&mut self, ui: &mut egui::Ui, core: &mut Playout) {
        let cur = core.current;
        let st = core.status.clone();
        let last =
            cur.and_then(|c| core.playlist[..c.min(core.playlist.len())].iter().rev().find(|e| e.is_file())).map(|e| e.track.clone());
        let now = core.on_air.clone().filter(|_| st.has_track);
        let from = cur.map(|c| c + 1).unwrap_or(0);
        let next = core.playlist.iter().skip(from).find(|e| e.is_file()).map(|e| e.track.clone());
        let mut which = self.info_pick;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut which, 0, tr("◀ Last"));
            ui.selectable_value(&mut which, 1, RichText::new(tr("● On air")).strong());
            ui.selectable_value(&mut which, 2, tr("Next ▶"));
        });
        self.info_pick = which;
        ui.separator();
        let t = match which {
            0 => last,
            2 => next,
            _ => now,
        };
        let Some(t) = t else {
            ui.label(RichText::new(["Nothing has played yet.", "Nothing is on air.", "Nothing is coming up."][which.min(2)]).color(GRAY));
            return;
        };
        ui.horizontal(|ui| {
            if which == 1 {
                self.album_art(ui, Some(t.path.as_path()), 84.0);
            }
            ui.vertical(|ui| {
                ui.label(RichText::new(if t.title.is_empty() { t.label() } else { t.title.clone() }).size(18.0).strong());
                if !t.artist.is_empty() {
                    ui.label(RichText::new(&t.artist).size(15.0));
                }
                let mut bits = vec![];
                if !t.album.is_empty() {
                    bits.push(t.album.clone());
                }
                if !t.year.is_empty() {
                    bits.push(t.year.clone());
                }
                if !t.genre.is_empty() {
                    bits.push(t.genre.clone());
                }
                bits.push(fmt(t.duration));
                ui.label(RichText::new(bits.join(" · ")).color(GRAY));
                if which == 1 && st.total > 0.0 {
                    ui.add(
                        egui::ProgressBar::new((st.pos / st.total).clamp(0.0, 1.0))
                            .desired_width(180.0)
                            .text(format!("{} left", fmt(st.total - st.pos))),
                    );
                }
            });
        });
        if !t.comment.trim().is_empty() {
            ui.label(RichText::new(format!("Tag comment: {}", t.comment.trim())).small().color(GRAY));
        }
        if let Some(n) = core.plays.get(&t.path).and_then(|&ts| chrono::DateTime::from_timestamp(ts, 0)) {
            ui.label(RichText::new(format!("Last played {}", n.with_timezone(&Local).format("%a %d %b %H:%M"))).small().color(GRAY));
        }
        ui.add_space(6.0);
        let song_key = t.path.to_string_lossy().to_string();
        let artist_key = t.artist.trim().to_lowercase();
        ui.strong(tr("About this song"));
        let w = ui.available_width().clamp(160.0, 640.0) - 8.0;
        let song = self.notes.songs.entry(song_key.clone()).or_default();
        if ui
            .add(
                egui::TextEdit::multiline(song).desired_rows(3).desired_width(w).hint_text(tr("Talking points, chart facts, dedications…")),
            )
            .changed()
        {
            self.notes_dirty = true;
        }
        if !artist_key.is_empty() {
            ui.strong(format!("About {}", t.artist.trim()));
            let a = self.notes.artists.entry(artist_key.clone()).or_default();
            if ui
                .add(egui::TextEdit::multiline(a).desired_rows(3).desired_width(w).hint_text(tr("Shared by every song by this artist")))
                .changed()
            {
                self.notes_dirty = true;
            }
        }
        ui.label(RichText::new(t.path.display().to_string()).small().color(GRAY));
        // don't keep empty notes around
        if self.notes.songs.get(&song_key).is_some_and(|v| v.is_empty()) {
            self.notes.songs.remove(&song_key);
        }
        if self.notes.artists.get(&artist_key).is_some_and(|v| v.is_empty()) {
            self.notes.artists.remove(&artist_key);
        }
    }

    // ------------------------------------------------------- file explorer
    /// The file explorer, in a panel or its own window (`key` tells them apart). While connected to a
    /// server it shows the server's folders.
    pub(super) fn tab_file_explorer(&mut self, ui: &mut egui::Ui, key: String, core: &mut Playout) {
        let fs = self.fs();
        let start = || {
            if fs.is_server() {
                return PathBuf::new(); // the server says where to start
            }
            core.cfg
                .library_folders
                .first()
                .map(PathBuf::from)
                .or_else(dirs::audio_dir)
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| PathBuf::from("/"))
        };
        let dir = self.fx_dir.entry(key.clone()).or_insert_with(start).clone();
        let all = self.fx_all.contains(&key);
        // the search, as the words it looks for (so extra spaces don't start another search)
        let words = crate::playout::sync::search_words(self.fx_search.get(&key).map_or("", |q| q.as_str()));
        let query = words.join(" ");
        let searching = !query.is_empty();
        let listed = self.fx_list.get(&key).filter(|(d, _, _, _)| *d == dir).map(|(_, q, _, l)| (q.clone(), l.clone()));
        // a listing made for another search shows, filtered, until the new one arrives
        let fresh = listed.as_ref().is_some_and(|(q, _)| *q == query);
        let listed = listed.map(|(_, l)| l);
        let mut go: Option<PathBuf> = None;
        // new folder, move (cut and paste, or drag onto a folder) and the Recycle Bin
        let may_change = self.perm.edit_playlists || self.perm.jingles || self.perm.settings;
        let mut op: Option<FxOp> = None;
        let up = listed.as_ref().and_then(|l| l.parent.clone()).or_else(|| dir.parent().map(|p| p.to_path_buf()));
        ui.horizontal_wrapped(|ui| {
            let r = ui.small_button("⬆").on_hover_text(tr("Up one folder"));
            if r.clicked() {
                go = up.clone();
            }
            if let Some(up) = &up {
                self.fx_drop_target(ui, &r, up, &mut op);
            }
            let places = match &listed {
                Some(l) => l.places.clone(),
                None if fs.is_server() => vec![],
                None => crate::library::drive_roots().to_vec(),
            };
            for root in places {
                let label = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| root.display().to_string());
                let r = ui.small_button(label.trim_end_matches('\\')).on_hover_text(root.display().to_string());
                if r.clicked() {
                    go = Some(root.clone());
                }
                self.fx_drop_target(ui, &r, &root, &mut op);
            }
            if ui.add_enabled(self.perm.edit_playlists, egui::Button::new(tr("Add folder to playlist")).small()).clicked() {
                self.add_files_later(self.view_pl, Some(usize::MAX), vec![dir.clone()]);
            }
            let mut a = all;
            if ui.checkbox(&mut a, tr("All files")).on_hover_text(tr("Show every file in the folder, not only audio")).changed() {
                if a {
                    self.fx_all.insert(key.clone());
                } else {
                    self.fx_all.remove(&key);
                }
                self.fx_list.remove(&key);
            }
        });
        ui.horizontal(|ui| {
            let mut q = self.fx_search.get(&key).cloned().unwrap_or_default();
            let clear = !q.is_empty() && ui.small_button("✖").on_hover_text(tr("Clear the search")).clicked();
            let r = ui.add(
                egui::TextEdit::singleline(&mut q)
                    .hint_text(format!("🔍 {}", tr("Search this folder and its sub-folders")))
                    .desired_width(f32::INFINITY),
            );
            if clear || (r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape))) {
                q.clear();
            }
            if q.is_empty() {
                self.fx_search.remove(&key);
            } else {
                self.fx_search.insert(key.clone(), q);
            }
        });
        let where_ = if fs.is_server() { format!("{} {}", tr("Server:"), dir.display()) } else { dir.display().to_string() };
        ui.label(RichText::new(where_).small().color(GRAY));
        let server = fs.is_server();
        let picked: Vec<PathBuf> = {
            let sel = self.fx_sel.get(&key).map(|(s, _)| s);
            // (in the order they are listed)
            listed
                .as_ref()
                .map(|l| l.entries.iter().filter(|e| sel.is_some_and(|s| s.contains(&e.path))).map(|e| e.path.clone()).collect())
                .unwrap_or_default()
        };
        let cut = self.fx_cut.as_ref().filter(|(s, _)| *s == server).map(|(_, c)| c.clone()).unwrap_or_default();
        if may_change {
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!self.fx_busy, |ui| {
                    if ui.small_button(format!("📁 {}", tr("New folder"))).on_hover_text(tr("Make a folder in this folder")).clicked() {
                        self.fx_new.insert(key.clone(), String::new());
                    }
                    let n = picked.len();
                    let many = if n > 1 { format!(" ({n})") } else { String::new() };
                    if ui
                        .add_enabled(n > 0, egui::Button::new(format!("✂ {}{many}", tr("Cut"))).small())
                        .on_hover_text(tr("Pick files or folders to move, then open where they go and click Paste"))
                        .clicked()
                    {
                        self.fx_cut = Some((server, picked.clone()));
                        self.fx_note = None;
                    }
                    let paste =
                        if cut.len() > 1 { format!("📋 {} ({})", tr("Paste"), cut.len()) } else { format!("📋 {}", tr("Paste")) };
                    if ui
                        .add_enabled(!cut.is_empty(), egui::Button::new(paste).small())
                        .on_hover_text(tr("Move what you cut into this folder"))
                        .clicked()
                    {
                        op = Some(FxOp::Move(cut.clone(), dir.clone()));
                    }
                    if ui
                        .add_enabled(n > 0, egui::Button::new(format!("🗑 {}{many}", bin_action(server))).small())
                        .on_hover_text(tr("They can be put back from there"))
                        .clicked()
                    {
                        self.fx_trash = Some((key.clone(), picked.clone()));
                    }
                });
                if self.fx_busy {
                    ui.spinner();
                }
            });
        }
        if let Some(name) = self.fx_new.get_mut(&key) {
            let mut done = false;
            ui.horizontal(|ui| {
                ui.label("📁");
                let r = ui.add(egui::TextEdit::singleline(name).hint_text(tr("New folder name")).desired_width(180.0));
                if !r.has_focus() && name.is_empty() && !r.lost_focus() {
                    r.request_focus();
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let ok = crate::playout::sync::folder_name_ok(name);
                if ui.add_enabled(ok.is_ok(), egui::Button::new(tr("Create")).small()).clicked() || (enter && ok.is_ok()) {
                    op = Some(FxOp::NewFolder(dir.clone(), name.trim().to_string()));
                    done = true;
                }
                if ui.small_button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    done = true;
                }
                if let (Err(e), false) = (&ok, name.is_empty()) {
                    ui.colored_label(RED, RichText::new(e).small());
                }
            });
            if done {
                self.fx_new.remove(&key);
            }
        }
        if let Some((_, items)) = self.fx_trash.as_ref().filter(|(k, _)| *k == key).cloned() {
            let mut answered = false;
            ui.horizontal_wrapped(|ui| {
                let what = match items.as_slice() {
                    [one] => one.file_name().map(|n| format!("\"{}\"", n.to_string_lossy())).unwrap_or_default(),
                    many => items_text(many.len()),
                };
                ui.label(format!("{} {what}?", bin_action(server)));
                if ui.small_button(RichText::new(bin_action(server)).color(RED)).clicked() {
                    op = Some(FxOp::Trash(items.clone()));
                    answered = true;
                }
                if ui.small_button(tr("Keep")).clicked() {
                    answered = true;
                }
            });
            if answered {
                self.fx_trash = None;
            }
        }
        if let Some((err, text)) = self.fx_note.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(text).small().color(if err { RED } else { GRAY }));
                if ui.small_button("✖").on_hover_text(tr("Hide")).clicked() {
                    self.fx_note = None;
                }
            });
        }
        if !cut.is_empty() {
            ui.label(
                RichText::new(format!("✂ {} {}", items_text(cut.len()), tr("cut: open the folder they go to and click Paste")))
                    .small()
                    .color(GRAY),
            );
        }
        ui.separator();
        // the folder is listed when it changes, on Refresh, or every few seconds — not every frame, and
        // off the UI thread (network and cloud drives, and servers, can take seconds to answer). A search
        // reads every sub-folder, so it is redone less often, and only one runs at a time for each
        // explorer: typing starts the next search when the last one is done.
        let every = Duration::from_secs(if searching { 30 } else { 5 });
        let stale = self.fx_list.get(&key).is_none_or(|(d, q, t, _)| *d != dir || *q != query || t.elapsed() > every);
        let busy = self.fx_loading.get(&key).is_some_and(|(d, _)| *d == dir);
        if stale && !busy {
            self.fx_loading.insert(key.clone(), (dir.clone(), query.clone()));
            let (k, d, q, folders, fs) = (key.clone(), dir.clone(), query.clone(), core.cfg.library_folders.clone(), fs.clone());
            self.dlg(move || {
                let mut list = fs.search(&d, &q, all, &folders);
                if !q.is_empty() {
                    // (a server too old to search sends the folder itself)
                    let words = crate::playout::sync::search_words(&q);
                    list.entries.retain(|e| crate::playout::sync::name_matches(&e.path, &words));
                }
                Some(super::Dlg::FolderList(k, d, q, list))
            });
        }
        let listing = listed.is_none() || (searching && !fresh);
        if listing {
            ui.horizontal(|ui| {
                ui.spinner();
                if searching {
                    ui.label(RichText::new(tr("Searching…")).small().color(GRAY));
                }
            });
        }
        let list = listed.unwrap_or_default();
        if !list.error.is_empty() {
            ui.colored_label(RED, &list.error);
        } else if fresh && searching {
            let n = list.entries.len();
            let found = if n == 1 { tr("1 match").to_string() } else { format!("{n} {}", tr("matches")) };
            ui.label(RichText::new(found).small().color(GRAY));
            if list.truncated {
                ui.label(
                    RichText::new(tr("The search stopped early: there were too many matches, or the folder is too big. Type more of the name, or open a sub-folder first."))
                        .small()
                        .color(GRAY),
                );
            }
        }
        let mut add: Vec<PathBuf> = vec![];
        // only the rows in view are drawn; the others just take their space (big folders stay smooth)
        let row_h = (ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y)
            .max(ui.spacing().interact_size.y)
            + ui.spacing().item_spacing.y;
        let mut skipped = 0.0;
        // while a search runs, the last listing shows narrowed to it
        let narrow = searching && !fresh;
        for e in list.entries.iter().filter(|e| !narrow || crate::playout::sync::name_matches(&e.path, &words)).take(5000) {
            let row = egui::Rect::from_min_size(ui.cursor().min + egui::vec2(0.0, skipped), egui::vec2(1.0, row_h));
            if !ui.is_rect_visible(row) {
                skipped += row_h;
                continue;
            }
            if skipped > 0.0 {
                ui.add_space(skipped);
                skipped = 0.0;
            }
            let p = &e.path;
            let audio = e.dir || crate::library::is_audio(p);
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let text = if e.dir {
                RichText::new(format!("📁 {name}"))
            } else if audio {
                RichText::new(format!("🎵 {name}"))
            } else {
                RichText::new(format!("   {name}")).color(GRAY)
            };
            // a search result in a sub-folder says which one, after its name
            let sub =
                p.parent().and_then(|f| f.strip_prefix(&dir).ok()).filter(|f| !f.as_os_str().is_empty()).map(|f| f.display().to_string());
            let mut job = egui::text::LayoutJob::default();
            text.append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
            if let Some(sub) = &sub {
                RichText::new(format!("   {sub}")).small().color(GRAY).append_to(
                    &mut job,
                    ui.style(),
                    egui::FontSelection::Default,
                    egui::Align::Center,
                );
            }
            let selected = self.fx_sel.get(&key).is_some_and(|(s, _)| s.contains(p));
            let cut_now = cut.contains(p);
            let job = if cut_now {
                // (cut: shown in italics, marked, until it is pasted)
                let mut j = job;
                for sec in &mut j.sections {
                    sec.format.italics = true;
                }
                RichText::new("   ✂").small().color(GRAY).append_to(&mut j, ui.style(), egui::FontSelection::Default, egui::Align::Center);
                j
            } else {
                job
            };
            let r = ui.selectable_label(selected, job).interact(egui::Sense::drag());
            if !e.dir {
                r.clone().on_hover_text(format!("{} · {}", p.display(), size_text(e.size)));
            } else {
                self.fx_drop_target(ui, &r, p, &mut op);
            }
            if r.clicked() || (r.secondary_clicked() && !selected) || (r.drag_started() && !selected) {
                let (mods, order) = (ui.input(|i| i.modifiers), &list.entries);
                let (sel, anchor) = self.fx_sel.entry(key.clone()).or_default();
                if r.clicked() && mods.command {
                    if !sel.remove(p) {
                        sel.insert(p.clone());
                    }
                    *anchor = Some(p.clone());
                } else if r.clicked() && mods.shift && anchor.is_some() {
                    let at = |x: &PathBuf| order.iter().position(|e| e.path == *x);
                    if let (Some(a), Some(b)) = (anchor.as_ref().and_then(at), at(p)) {
                        sel.clear();
                        sel.extend(order[a.min(b)..=a.max(b)].iter().map(|e| e.path.clone()));
                    }
                } else {
                    sel.clear();
                    sel.insert(p.clone());
                    *anchor = Some(p.clone());
                }
            }
            if r.drag_started() && (self.perm.edit_playlists || may_change) {
                // the picked rows go together (to a playlist, or onto a folder here to move them);
                // a folder is listed when it is dropped on a playlist, off the UI thread
                let sel = self.fx_sel.get(&key).map(|(s, _)| s.clone()).unwrap_or_default();
                let paths: Vec<PathBuf> = list.entries.iter().filter(|e| sel.contains(&e.path)).map(|e| e.path.clone()).collect();
                let paths = if paths.is_empty() { vec![p.clone()] } else { paths };
                self.fx_drag = paths.clone();
                r.dnd_set_drag_payload(super::plview::DragFiles(paths));
            }
            let menu_items = if selected && picked.len() > 1 { picked.clone() } else { vec![p.clone()] };
            if !audio {
                // shown, but not something a playlist can play
                if may_change {
                    r.context_menu(|ui| self.fx_file_menu(ui, &key, server, e, &menu_items, &cut, &mut op));
                }
                continue;
            }
            if r.double_clicked() {
                if e.dir {
                    go = Some(p.clone());
                } else {
                    add.push(p.clone());
                }
            }
            r.context_menu(|ui| {
                if !self.perm.edit_playlists {
                    ui.label(RichText::new(tr("Your account can't change playlists")).small().color(GRAY));
                } else {
                    if ui.button(tr("Add to playlist")).clicked() {
                        add.extend(menu_items.iter().cloned());
                        ui.close_menu();
                    }
                    if !e.dir && menu_items.len() == 1 && ui.button(tr("Insert after selected row")).clicked() {
                        let at = self.insert_pos(core);
                        let rows: Vec<PlEntry> = vec![core.entry_quick(p)];
                        core.with_tab(self.view_pl, |c| c.insert_rows(at, rows));
                        ui.close_menu();
                    }
                }
                if may_change {
                    ui.separator();
                    self.fx_file_menu(ui, &key, server, e, &menu_items, &cut, &mut op);
                }
            });
        }
        if skipped > 0.0 {
            ui.add_space(skipped);
        }
        if list.entries.is_empty() && !listing && list.error.is_empty() {
            let empty = if searching {
                tr("Nothing here or in its sub-folders matches the search.")
            } else if all {
                tr("This folder is empty.")
            } else {
                tr("No folders or audio files here.")
            };
            ui.label(RichText::new(empty).color(GRAY));
        }
        if !add.is_empty() && self.perm.edit_playlists {
            self.add_files_later(self.view_pl, Some(usize::MAX), add);
        }
        if !egui::DragAndDrop::has_any_payload(ui.ctx()) {
            self.fx_drag.clear();
        }
        if let Some(op) = op {
            self.fx_run(op, fs.clone());
        }
        if let Some(p) = go {
            // opening a folder shows what's in it, so the search and the picked rows end
            self.fx_search.remove(&key);
            self.fx_sel.remove(&key);
            self.fx_new.remove(&key);
            if self.fx_trash.as_ref().is_some_and(|(k, _)| *k == key) {
                self.fx_trash = None;
            }
            self.fx_dir.insert(key, p);
        }
        ui.small(tr("Double-click a folder to open it, or a file to add it to the playlist you're viewing."));
        if may_change {
            ui.small(tr("Drag files onto a folder (or ⬆) to move them there. Ctrl+click or Shift+click picks more than one."));
        }
    }

    /// The explorer's file commands for the rows a context menu was opened on.
    #[allow(clippy::too_many_arguments)]
    fn fx_file_menu(
        &mut self,
        ui: &mut egui::Ui,
        key: &str,
        server: bool,
        e: &crate::playout::sync::FsEntry,
        items: &[PathBuf],
        cut: &[PathBuf],
        op: &mut Option<FxOp>,
    ) {
        let many = if items.len() > 1 { format!(" ({})", items.len()) } else { String::new() };
        if ui.add_enabled(!self.fx_busy, egui::Button::new(format!("✂ {}{many}", tr("Cut")))).clicked() {
            self.fx_cut = Some((server, items.to_vec()));
            self.fx_note = None;
            ui.close_menu();
        }
        if e.dir
            && !cut.is_empty()
            && ui.add_enabled(!self.fx_busy, egui::Button::new(format!("📋 {}", tr("Paste into this folder")))).clicked()
        {
            *op = Some(FxOp::Move(cut.to_vec(), e.path.clone()));
            ui.close_menu();
        }
        if ui.add_enabled(!self.fx_busy, egui::Button::new(format!("🗑 {}{many}", bin_action(server)))).clicked() {
            self.fx_trash = Some((key.to_string(), items.to_vec()));
            ui.close_menu();
        }
    }

    /// Let `r` (a folder row or button) take files dragged in an explorer, moving them into `folder`.
    fn fx_drop_target(&mut self, ui: &egui::Ui, r: &egui::Response, folder: &std::path::Path, op: &mut Option<FxOp>) {
        if self.fx_drag.is_empty() || self.fx_busy || self.fx_drag.iter().any(|d| d == folder) {
            return;
        }
        let ours = |f: &super::plview::DragFiles| f.0 == self.fx_drag;
        if r.dnd_hover_payload::<super::plview::DragFiles>().is_some_and(|f| ours(&f)) {
            ui.painter().rect_stroke(r.rect, 3.0, egui::Stroke::new(2.0_f32, ACCENT), egui::StrokeKind::Inside);
            egui::show_tooltip_at_pointer(ui.ctx(), ui.layer_id(), egui::Id::new("fx_move_tip"), |ui| {
                ui.label(format!(
                    "{} {}",
                    tr("Move to"),
                    folder.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| folder.display().to_string())
                ));
            });
        }
        if let Some(f) = super::plview::released::<super::plview::DragFiles>(r) {
            if ours(&f) {
                *op = Some(FxOp::Move(f.0.clone(), folder.to_path_buf()));
            }
            self.fx_drag.clear();
        }
    }

    /// Start a file explorer change off the UI thread; every explorer lists its folder again when it's done.
    fn fx_run(&mut self, op: FxOp, fs: crate::link::Fs) {
        self.fx_busy = true;
        self.fx_note = None;
        let (moved, binned, made) = (tr("Moved"), tr("Moved to the bin:"), tr("Made the folder"));
        self.dlg(move || {
            Some(match op {
                FxOp::NewFolder(parent, name) => super::Dlg::FileOp(made, fs.new_folder(&parent, &name)),
                FxOp::Move(paths, dest) => super::Dlg::FileOp(moved, fs.move_to(&paths, &dest)),
                FxOp::Trash(paths) => super::Dlg::FileOp(binned, fs.trash(&paths)),
            })
        });
    }

    // ------------------------------------------------------------------ log
    fn tab_log(&mut self, ui: &mut egui::Ui, core: &mut Playout) {
        ui.horizontal(|ui| {
            ui.strong(tr("LOG"));
            if ui.small_button(tr("Clear")).clicked() {
                core.log.clear();
            }
        });
        egui::Grid::new("log_grid").striped(true).num_columns(2).spacing([10.0, 2.0]).show(ui, |ui| {
            for l in core.log.iter().rev().take(400) {
                let c = if l.error { RED } else { ui.visuals().text_color() };
                ui.label(RichText::new(&l.time).monospace().color(GRAY));
                ui.label(RichText::new(&l.text).color(c));
                ui.end_row();
            }
        });
        if core.log.is_empty() {
            ui.label(RichText::new(tr("Nothing logged yet.")).color(GRAY));
        }
    }

    // ------------------------------------------------------- song requests
    fn tab_song_requests(&mut self, ui: &mut egui::Ui, core: &mut Playout) {
        self.az_requests_panel(ui, core);
    }

    // --------------------------------------------------------- AUX playlist
    /// Another view of any playlist (handy on a second screen). Double-click plays a row.
    fn tab_aux_playlist(&mut self, ui: &mut egui::Ui, pane: Pane, core: &mut Playout) {
        let key = pane.key();
        let n_tabs = core.tabs.len();
        let mut which = *self.aux_pl.entry(key.clone()).or_insert(core.playing_tab);
        if which >= n_tabs {
            which = core.playing_tab;
        }
        ui.horizontal_wrapped(|ui| {
            for i in 0..n_tabs {
                let live = i == core.playing_tab;
                let name = if live { format!("▶ {}", core.tabs[i].name) } else { core.tabs[i].name.clone() };
                if ui.selectable_label(which == i, name).clicked() {
                    which = i;
                }
            }
        });
        self.aux_pl.insert(key.clone(), which);
        let on_air = which == core.playing_tab;
        let state = core.state;
        let sel = self.aux_sel.entry(key.clone()).or_default();
        let mut play: Option<usize> = None;
        let mut remove = false;
        let playing = state != PlayState::Stopped;
        let dark = ui_dark(&self.workzones);
        // the table is drawn with the tab swapped in, so start times are only worked out for the rows in view
        core.with_tab(which, |c| {
            let mut starts = c.starts(on_air);
            let cur = c.current;
            let rows = &c.playlist;
            TableBuilder::new(ui)
                .id_salt(("aux_pl", key.clone()))
                .striped(true)
                .sense(egui::Sense::click())
                .column(Column::exact(34.0))
                .column(Column::remainder().at_least(80.0).clip(true))
                .column(Column::exact(52.0))
                .column(Column::exact(if c.cfg.clock_12h { 84.0 } else { 70.0 }))
                .header(20.0, |mut h| {
                    for t in ["#", "Title", "Length", "Start"] {
                        h.col(|ui| {
                            ui.strong(tr(t));
                        });
                    }
                })
                .body(|body| {
                    body.rows(22.0, rows.len(), |mut row| {
                        let i = row.index();
                        let e = &rows[i];
                        let is_cur = on_air && playing && cur == Some(i);
                        row.set_selected(sel.contains(&i));
                        let st = starts.get(i);
                        let col = row_text_color(e, is_cur, st.is_some_and(|s| s.skipped), dark, c.row_missing(e));
                        row.col(|ui| {
                            row_background(ui, e, is_cur);
                            ui.label(RichText::new(if is_cur { "▶".to_string() } else { (i + 1).to_string() }).color(col));
                        });
                        row.col(|ui| {
                            row_background(ui, e, is_cur);
                            ui.add(egui::Label::new(RichText::new(e.title()).color(col)).truncate());
                        });
                        row.col(|ui| {
                            row_background(ui, e, is_cur);
                            ui.label(RichText::new(e.length_text()).color(col));
                        });
                        row.col(|ui| {
                            row_background(ui, e, is_cur);
                            let t = match st {
                                Some(s) if s.skipped => "skip".to_string(),
                                Some(s) => s.at.format(c.cfg.time_fmt(true)).to_string(),
                                None => String::new(),
                            };
                            ui.label(RichText::new(t).color(col));
                        });
                        let r = row.response();
                        if r.clicked() {
                            sel.clear();
                            sel.insert(i);
                        }
                        if r.double_clicked() {
                            play = Some(i);
                        }
                        r.context_menu(|ui| {
                            if ui.button(tr("▶ Play now")).clicked() {
                                play = Some(i);
                                ui.close_menu();
                            }
                            if ui.button(tr("🗑 Remove")).clicked() {
                                sel.clear();
                                sel.insert(i);
                                remove = true;
                                ui.close_menu();
                            }
                        });
                    });
                });
        });
        if let Some(i) = play {
            let xf = if core.state == PlayState::Playing { core.cfg.crossfade_secs } else { 0.0 };
            core.with_tab(which, |c| c.play_index(i, xf));
        }
        if remove {
            let s = std::mem::take(sel);
            core.with_tab(which, |c| c.remove(&s));
        }
    }
}

pub(super) fn ui_dark(w: &WorkzoneSet) -> bool {
    w.dark
}

/// Text colour of a playlist row.
/// `missing`: the file isn't there (on the server, when connected to one).
pub(super) fn row_text_color(e: &PlEntry, is_cur: bool, skipped: bool, dark: bool, missing: bool) -> Color32 {
    if matches!(e.kind, ItemKind::HourInfo { .. }) {
        return if dark { Color32::from_rgb(255, 150, 200) } else { Color32::from_rgb(170, 30, 110) };
    }
    let normal = if dark { Color32::from_gray(225) } else { Color32::from_rgb(28, 34, 46) };
    if is_cur {
        return if dark { Color32::from_rgb(110, 230, 130) } else { Color32::from_rgb(15, 120, 40) };
    }
    if skipped || e.played {
        return Color32::from_gray(140);
    }
    if missing {
        return Color32::from_rgb(200, 50, 50);
    }
    match e.kind {
        ItemKind::HourMarker { .. } => {
            if dark {
                Color32::from_rgb(255, 170, 170)
            } else {
                Color32::from_rgb(150, 20, 30)
            }
        }
        ItemKind::Comment(_) => {
            if dark {
                Color32::from_rgb(230, 210, 140)
            } else {
                Color32::from_rgb(120, 90, 0)
            }
        }
        _ => normal,
    }
}

/// RadioBOSS-style row tints: pink hour markers, yellow comments, blue for other special items.
pub(super) fn row_background(ui: &mut egui::Ui, e: &PlEntry, is_cur: bool) {
    let dark = ui.visuals().dark_mode;
    let c = if is_cur {
        Some(if dark { Color32::from_rgba_unmultiplied(60, 160, 80, 60) } else { Color32::from_rgb(214, 245, 214) })
    } else {
        match e.kind {
            ItemKind::HourMarker { .. } => {
                Some(if dark { Color32::from_rgba_unmultiplied(200, 60, 80, 70) } else { Color32::from_rgb(255, 214, 214) })
            }
            ItemKind::Comment(_) => {
                Some(if dark { Color32::from_rgba_unmultiplied(200, 170, 40, 50) } else { Color32::from_rgb(255, 248, 205) })
            }
            ItemKind::HourInfo { .. } => {
                Some(if dark { Color32::from_rgba_unmultiplied(220, 80, 160, 40) } else { Color32::from_rgb(252, 232, 244) })
            }
            ItemKind::Track | ItemKind::VoiceTrack => None,
            _ => Some(if dark { Color32::from_rgba_unmultiplied(70, 120, 200, 45) } else { Color32::from_rgb(226, 238, 252) }),
        }
    };
    if let Some(c) = c {
        ui.painter().rect_filled(ui.max_rect().expand2(egui::vec2(4.0, 1.0)), 0.0, c);
    }
}

/// A file explorer change, run off the UI thread by `App::fx_run`.
enum FxOp {
    /// (in this folder, the name)
    NewFolder(PathBuf, String),
    /// (these, into this folder)
    Move(Vec<PathBuf>, PathBuf),
    Trash(Vec<PathBuf>),
}

/// "Move to Recycle Bin" / "Move to Trash", as the system the files are on calls it.
fn bin_action(server: bool) -> &'static str {
    if server {
        tr("Move to the server's Recycle Bin / Trash")
    } else if cfg!(windows) {
        tr("Move to Recycle Bin")
    } else {
        tr("Move to Trash")
    }
}

/// "1 item" / "3 items"
pub(super) fn items_text(n: usize) -> String {
    if n == 1 {
        tr("1 item").to_string()
    } else {
        format!("{n} {}", tr("items"))
    }
}

/// "3.2 MB"
fn size_text(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{} KB", b >> 10),
        b => format!("{b} bytes"),
    }
}

/// Show a resizable panel at the size the user chose (`want`), squeezed into `range` when the window is too
/// small for it. egui keeps only the size it last drew, so a squeeze (a smaller window at startup, the
/// other panel growing) would otherwise become the new size and the user's choice would be lost.
/// Returns true while the user is dragging the panel's edge; the caller then stores the new size.
fn keep_panel_size(ctx: &egui::Context, id: egui::Id, want: f32, range: std::ops::RangeInclusive<f32>, width: bool) -> bool {
    if ctx.read_response(id.with("__resize")).is_some_and(|r| r.dragged()) {
        return true;
    }
    let size = want.clamp(*range.start(), range.end().max(*range.start()));
    let state = egui::containers::panel::PanelState::load(ctx, id);
    let current = state.map(|s| if width { s.rect.width() } else { s.rect.height() });
    if current.is_some_and(|c| (c - size).abs() < 0.5) {
        return false;
    }
    let mut rect = state.map_or(egui::Rect::ZERO, |s| s.rect);
    if width {
        rect.set_width(size);
    } else {
        rect.set_height(size);
    }
    ctx.data_mut(|d| d.insert_persisted(id, egui::containers::panel::PanelState { rect }));
    false
}
