//! JetBrains-style "Search Everywhere": one picker that searches project files
//! and project symbols (via the language servers' workspace symbols) at once.
//!
//! Kept as a standalone crate so the fork only touches a few wiring lines in
//! upstream code, which keeps rebasing onto new Zed releases cheap.

use editor::{Bias, Editor, SelectionEffects, scroll::Autoscroll, styled_runs_for_code_label};
use file_icons::FileIcons;
use fuzzy::{StringMatch, StringMatchCandidate};
use fuzzy_nucleo::PathMatch;
use gpui::{
    App, Context, DismissEvent, Entity, HighlightStyle, ParentElement, StyledText, Task, TaskExt,
    WeakEntity, Window, actions,
};
use ordered_float::OrderedFloat;
use picker::{Picker, PickerDelegate, PreviewUpdate};
use project::{PathMatchCandidateSet, Project, ProjectPath, Symbol, lsp_store::SymbolLocation};
use std::{
    cmp::Reverse,
    path::Path,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
};
use ui::{HighlightedLabel, LabelLike, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt;
use project::WorktreeId;
use settings::Settings;
use theme::ActiveTheme;
use theme_settings::ThemeSettings;
use workspace::Workspace;

actions!(
    search_everywhere,
    [
        /// Opens a picker that searches project files and symbols together.
        Toggle
    ]
);

const MAX_FILE_MATCHES: usize = 20;
const MAX_SYMBOL_MATCHES: usize = 80;

pub fn init(cx: &mut App) {
    cx.observe_new(
        |workspace: &mut Workspace, _window, _: &mut Context<Workspace>| {
            workspace.register_action(|workspace, _: &Toggle, window, cx| {
                let project = workspace.project().clone();
                let handle = cx.entity().downgrade();
                workspace.toggle_modal(window, cx, move |window, cx| {
                    let delegate = SearchEverywhereDelegate::new(handle, project.clone());
                    let preview = picker_preview::editor_preview(project, window, cx);
                    Picker::uniform_list_with_preview(delegate, preview, window, cx)
                })
            });
        },
    )
    .detach();
}

enum Item {
    File(PathMatch),
    /// `candidate_id` indexes into `SearchEverywhereDelegate::symbols`.
    Symbol(StringMatch),
}

pub struct SearchEverywhereDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    items: Vec<Item>,
    symbols: Vec<Symbol>,
    selected_index: usize,
    search_count: usize,
    cancel_flag: Arc<AtomicBool>,
}

impl SearchEverywhereDelegate {
    fn new(workspace: WeakEntity<Workspace>, project: Entity<Project>) -> Self {
        Self {
            workspace,
            project,
            items: Vec::new(),
            symbols: Vec::new(),
            selected_index: 0,
            search_count: 0,
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn project_path_for_file(&self, path_match: &PathMatch, cx: &App) -> ProjectPath {
        let worktree_id = WorktreeId::from_usize(path_match.worktree_id);
        let is_single_file = self
            .project
            .read(cx)
            .worktree_for_id(worktree_id, cx)
            .is_some_and(|worktree| worktree.read(cx).is_single_file());
        ProjectPath {
            worktree_id,
            path: if is_single_file {
                util::rel_path::RelPath::empty_arc()
            } else {
                path_match.path.clone()
            },
        }
    }

    fn open_file(
        &self,
        path_match: &PathMatch,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let project_path = self.project_path_for_file(path_match, cx);
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let open_task = workspace.update(cx, |workspace, cx| {
            if secondary {
                workspace.split_path_preview(project_path, false, None, window, cx)
            } else {
                workspace.open_path_preview(project_path, None, true, false, true, window, cx)
            }
        });
        cx.spawn_in(window, async move |_, _| open_task.await.map(|_| ()))
            .detach_and_log_err(cx);
    }

    fn open_symbol(
        &self,
        symbol: Symbol,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let buffer = self
            .project
            .update(cx, |project, cx| project.open_buffer_for_symbol(&symbol, cx));
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let buffer = buffer.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                let position = buffer
                    .read(cx)
                    .clip_point_utf16(symbol.range.start, Bias::Left);
                let pane = if secondary {
                    workspace.adjacent_pane(window, cx)
                } else {
                    workspace.active_pane().clone()
                };
                let editor = workspace.open_project_item::<Editor>(
                    secondary.then_some(pane),
                    buffer,
                    true,
                    true,
                    true,
                    true,
                    window,
                    cx,
                );
                editor.update(cx, |editor, cx| {
                    let multibuffer_snapshot = editor.buffer().read(cx).snapshot(cx);
                    let Some(buffer_snapshot) = multibuffer_snapshot.as_singleton() else {
                        return;
                    };
                    let text_anchor = buffer_snapshot.anchor_before(position);
                    let Some(anchor) = multibuffer_snapshot.anchor_in_buffer(text_anchor) else {
                        return;
                    };
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).unfold(),
                        window,
                        cx,
                        |s| s.select_ranges([anchor..anchor]),
                    );
                });
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn render_file(&self, ix: usize, selected: bool, path_match: &PathMatch, cx: &App) -> ListItem {
        let full_path = path_match.path_prefix.join(&path_match.path);
        let full_path = full_path.as_unix_str();
        let name_start = full_path.rfind('/').map_or(0, |i| i + 1);
        let file_name = full_path[name_start..].to_string();
        let dir = full_path[..name_start].trim_end_matches('/').to_string();
        let (dir_positions, name_positions): (Vec<usize>, Vec<usize>) = path_match
            .positions
            .iter()
            .copied()
            .partition(|&pos| pos < name_start);
        let name_positions = name_positions
            .into_iter()
            .map(|pos| pos - name_start)
            .collect();

        let icon = FileIcons::get_icon(Path::new(&file_name), cx)
            .map(|icon| Icon::from_path(icon).color(Color::Muted))
            .unwrap_or_else(|| Icon::new(IconName::File).color(Color::Muted));

        ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .start_slot(icon)
            .child(
                h_flex()
                    .gap_2()
                    .child(HighlightedLabel::new(file_name, name_positions).single_line())
                    .child(
                        HighlightedLabel::new(dir, dir_positions)
                            .single_line()
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
    }

    fn render_symbol(
        &self,
        ix: usize,
        selected: bool,
        string_match: &StringMatch,
        cx: &App,
    ) -> Option<ListItem> {
        let symbol = self.symbols.get(string_match.candidate_id)?;
        let theme = cx.theme();
        let local_player = theme.players().local();
        let syntax_runs = styled_runs_for_code_label(&symbol.label, theme.syntax(), &local_player);
        let label = symbol.label.text.clone();
        let highlight_style = HighlightStyle {
            color: Some(theme.colors().text_accent),
            ..Default::default()
        };
        let highlights = gpui::combine_highlights(
            string_match
                .positions
                .iter()
                .map(|pos| (*pos..label.ceil_char_boundary(pos + 1), highlight_style)),
            syntax_runs,
        );

        let path = match &symbol.path {
            SymbolLocation::InProject(project_path) => project_path
                .path
                .display(self.project.read(cx).path_style(cx))
                .into_owned(),
            SymbolLocation::OutsideProject { abs_path, .. } => {
                abs_path.to_string_lossy().into_owned()
            }
        };
        let location = format!("{}:{}", path, symbol.range.start.0.row + 1);

        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::Code).color(Color::Muted))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            // LabelLike applies the default Label size; StyledText alone
                            // inherits the (larger) surrounding text size.
                            LabelLike::new().single_line().child(
                                StyledText::new(label.clone())
                                    .with_default_highlights(&label_text_style(cx), highlights),
                            ),
                        )
                        .child(
                            Label::new(location)
                                .single_line()
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                ),
        )
    }
}

/// Same font and size as a default `Label`, so symbol rows match file rows.
fn label_text_style(cx: &App) -> gpui::TextStyle {
    let settings = ThemeSettings::get_global(cx);
    gpui::TextStyle {
        color: cx.theme().colors().text,
        font_family: settings.ui_font.family.clone(),
        font_features: settings.ui_font.features.clone(),
        font_fallbacks: settings.ui_font.fallbacks.clone(),
        font_size: TextSize::Default.rems(cx).into(),
        font_weight: settings.ui_font.weight,
        line_height: gpui::relative(1.),
        ..Default::default()
    }
}

/// Sort key for one result; smaller sorts first. Results outside the project
/// go last, then JetBrains-like tiers on the item's *name* (exact, prefix,
/// substring, fuzzy, path-only), then the kind of result (definitions before
/// variables/properties that merely reuse a name), then the fuzzy score.
type RankKey = (bool, u8, u8, Reverse<OrderedFloat<f64>>);

/// Files rank between functions and top-level variables.
const FILE_KIND_RANK: u8 = 2;

/// Prefer real definitions over symbols that usually just reuse a name, such as
/// `const { foo } = bar()` or `{ foo: true }` inside another function.
fn symbol_kind_rank(symbol: &Symbol) -> u8 {
    use language::SymbolKind as K;
    let top_level = symbol
        .container_name
        .as_deref()
        .is_none_or(|container| container.trim().is_empty());
    match symbol.kind {
        K::Class | K::Interface | K::Struct | K::Enum | K::Module | K::Namespace | K::Package => 0,
        K::Function | K::Method | K::Constructor | K::Operator | K::Event => 1,
        K::Variable | K::Constant if top_level => 2,
        K::EnumMember | K::Field => 3,
        _ if top_level => 3,
        _ => 4,
    }
}

const TIER_FUZZY: u8 = 3;
const TIER_PATH_ONLY: u8 = 4;

fn name_tier(name: &str, query: &str) -> u8 {
    let name = name.to_lowercase();
    let query = query.to_lowercase();
    let stem = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem);
    if name == query || stem == query {
        0
    } else if name.starts_with(&query) {
        1
    } else if name.contains(&query) {
        2
    } else {
        TIER_FUZZY
    }
}

fn file_name(path_match: &PathMatch) -> String {
    let full_path = path_match.path_prefix.join(&path_match.path);
    let full_path = full_path.as_unix_str();
    full_path
        .rsplit('/')
        .next()
        .unwrap_or(full_path)
        .to_string()
}

/// Ranks file matches by how well their *file name* matches the query; files
/// that matched only through their directories sort after name matches.
async fn rank_files(
    files: Vec<PathMatch>,
    query: &str,
    cancel_flag: &AtomicBool,
    executor: gpui::BackgroundExecutor,
) -> Vec<(RankKey, Item)> {
    let names = files.iter().map(file_name).collect::<Vec<_>>();
    let candidates = names
        .iter()
        .enumerate()
        .map(|(id, name)| StringMatchCandidate::new(id, name))
        .collect::<Vec<_>>();
    let name_matches =
        fuzzy::match_strings(&candidates, query, false, true, files.len(), cancel_flag, executor)
            .await;
    let mut name_scores = vec![None; files.len()];
    for m in name_matches {
        name_scores[m.candidate_id] = Some(m.score);
    }
    files
        .into_iter()
        .zip(names)
        .zip(name_scores)
        .map(|((file, name), score)| {
            let key = match score {
                Some(score) => (
                    false,
                    name_tier(&name, query),
                    FILE_KIND_RANK,
                    Reverse(OrderedFloat(score)),
                ),
                None => (false, TIER_PATH_ONLY, FILE_KIND_RANK, Reverse(OrderedFloat(0.))),
            };
            (key, Item::File(file))
        })
        .collect()
}

impl PickerDelegate for SearchEverywhereDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "search everywhere"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search files and symbols...".into()
    }

    fn match_count(&self) -> usize {
        self.items.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        match self.items.get(self.selected_index)? {
            Item::File(path_match) => {
                let project_path = self.project_path_for_file(path_match, cx);
                let abs_path = self.project.read(cx).absolute_path(&project_path, cx)?;
                Some(PreviewUpdate::from_path(abs_path))
            }
            Item::Symbol(string_match) => {
                let symbol = self.symbols.get(string_match.candidate_id)?.clone();
                Some(PreviewUpdate::from_symbol(symbol))
            }
        }
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.cancel_flag.store(true, atomic::Ordering::Release);
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag = self.cancel_flag.clone();
        let search_id = util::post_inc(&mut self.search_count) + 1;

        let query = query.trim().to_string();
        log::debug!("search_everywhere: update_matches query={query:?} search_id={search_id}");
        if query.is_empty() {
            self.items.clear();
            self.symbols.clear();
            self.selected_index = 0;
            return Task::ready(());
        }

        let worktree_store = self.project.read(cx).worktree_store();
        let worktrees = worktree_store
            .read(cx)
            .visible_worktrees_and_single_files(cx)
            .collect::<Vec<_>>();
        let include_root_name = worktrees.len() > 1;
        let candidate_sets = worktrees
            .into_iter()
            .map(|worktree| {
                let worktree = worktree.read(cx);
                PathMatchCandidateSet {
                    snapshot: worktree.snapshot(),
                    include_ignored: worktree.root_entry().is_some_and(|entry| entry.is_ignored),
                    include_root_name,
                    candidates: project::Candidates::Files,
                }
            })
            .collect::<Vec<_>>();

        let symbols_task = self
            .project
            .update(cx, |project, cx| project.symbols(&query, cx));
        // Like project_symbols: support rust-analyzer's `path::Name` queries by
        // fuzzy-filtering only on the last segment.
        let symbol_query = query
            .rsplit_once("::")
            .map_or(query.as_str(), |(_, suffix)| suffix)
            .to_string();

        cx.spawn_in(window, async move |picker, cx| {
            let executor = cx.background_executor().clone();

            // 1. Files: fast, local — show them right away.
            let files = fuzzy_nucleo::match_path_sets(
                candidate_sets.as_slice(),
                &query,
                &None,
                fuzzy_nucleo::PathMatchOptions {
                    max_results: fuzzy_nucleo::MaxResults::limit::<MAX_FILE_MATCHES>(),
                    cancel_flag: Some(&cancel_flag),
                    ..Default::default()
                },
                executor.clone(),
            )
            .await;
            log::debug!(
                "search_everywhere: {} file matches (search_id={search_id}, cancelled={}, worktree sets={})",
                files.len(),
                cancel_flag.load(atomic::Ordering::Acquire),
                candidate_sets.len()
            );
            if cancel_flag.load(atomic::Ordering::Acquire) {
                return;
            }
            let mut ranked = rank_files(files, &query, &cancel_flag, executor.clone()).await;
            // Stable: equal keys keep the path matcher's order.
            ranked.sort_by_key(|(key, _)| *key);
            let shown_files = ranked
                .iter()
                .filter_map(|(_, item)| match item {
                    Item::File(file) => Some(file.clone()),
                    Item::Symbol(_) => None,
                })
                .collect::<Vec<_>>();
            let Ok(()) = picker.update_in(cx, |picker, window, cx| {
                let delegate = &mut picker.delegate;
                if delegate.search_count != search_id {
                    log::debug!("search_everywhere: stale files result, latest={}", delegate.search_count);
                    return;
                }
                delegate.items = shown_files.into_iter().map(Item::File).collect();
                delegate.symbols.clear();
                picker.set_selected_index(0, None, true, window, cx);
                cx.notify();
            }) else {
                return;
            };

            // 2. Symbols: ask the language servers, then fuzzy-rank locally.
            let Some(symbols) = symbols_task.await.log_err() else {
                return;
            };
            log::debug!("search_everywhere: {} symbols from language servers", symbols.len());
            let Ok((visible, external)) = picker.update(cx, |picker, cx| {
                let project = picker.delegate.project.read(cx);
                symbols
                    .iter()
                    .enumerate()
                    .map(|(id, symbol)| StringMatchCandidate::new(id, symbol.label.filter_text()))
                    .partition::<Vec<_>, _>(|candidate| match &symbols[candidate.id].path {
                        SymbolLocation::InProject(path) => project
                            .entry_for_path(path, cx)
                            .is_some_and(|entry| !entry.is_ignored),
                        SymbolLocation::OutsideProject { .. } => false,
                    })
            }) else {
                return;
            };

            let mut matches = fuzzy::match_strings(
                &visible,
                &symbol_query,
                false,
                true,
                MAX_SYMBOL_MATCHES,
                &cancel_flag,
                executor.clone(),
            )
            .await;
            let visible_count = matches.len();
            let mut external_matches = fuzzy::match_strings(
                &external,
                &symbol_query,
                false,
                true,
                MAX_SYMBOL_MATCHES.saturating_sub(matches.len()),
                &cancel_flag,
                executor,
            )
            .await;
            matches.append(&mut external_matches);
            for m in &mut matches {
                let filter_start = symbols[m.candidate_id].label.filter_range.start;
                for position in &mut m.positions {
                    *position += filter_start;
                }
            }
            if cancel_flag.load(atomic::Ordering::Acquire) {
                return;
            }
            ranked.extend(matches.into_iter().enumerate().map(|(ix, m)| {
                let symbol = &symbols[m.candidate_id];
                let key = (
                    ix >= visible_count,
                    name_tier(symbol.label.filter_text(), &symbol_query),
                    symbol_kind_rank(symbol),
                    Reverse(OrderedFloat(m.score)),
                );
                (key, Item::Symbol(m))
            }));
            ranked.sort_by_key(|(key, _)| *key);

            picker
                .update_in(cx, |picker, window, cx| {
                    let delegate = &mut picker.delegate;
                    if delegate.search_count != search_id {
                        return;
                    }
                    log::debug!("search_everywhere: {} results", ranked.len());
                    delegate.symbols = symbols;
                    delegate.items = ranked.into_iter().map(|(_, item)| item).collect();
                    picker.set_selected_index(0, None, true, window, cx);
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        match self.items.get(self.selected_index) {
            Some(Item::File(path_match)) => {
                let path_match = path_match.clone();
                self.open_file(&path_match, secondary, window, cx);
            }
            Some(Item::Symbol(string_match)) => {
                let Some(symbol) = self.symbols.get(string_match.candidate_id).cloned() else {
                    return;
                };
                self.open_symbol(symbol, secondary, window, cx);
            }
            None => return,
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.items.get(ix)? {
            Item::File(path_match) => Some(self.render_file(ix, selected, path_match, cx)),
            Item::Symbol(string_match) => self.render_symbol(ix, selected, string_match, cx),
        }
    }
}
