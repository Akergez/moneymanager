use fiber::prim::column;
use fiber::{
    ActiveScale as _, Banner, ButtonGroup, Command, Destination, Destinations, Env, Menu,
    Navigator, Page, Screen, Tabs,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, SharedString, Window, div};
use money_core::format::format_money;
use money_core::store::hex_encode;

use super::{Place, Section, Workspace};
use crate::book::{Filter, Mode};
use crate::shell::{
    CONTEXT, EditRecord, ExportCsv, GoBack, ImportCsv, NewRecord, NewTransfer, OpenBalance,
    OpenSettings, SelectNext, SelectPrevious, SetBalance, ShowCategories, ShowCharts, ShowTags,
    ShowTransactions, SyncNow, ToggleMode, ToggleRail,
};
use crate::ui::Lucide;

/// What the window's header says about the section that is up, and what it
/// offers: the section's title with what it holds, and its commands as one
/// group. Only a section's root page uses it; a page over the section draws
/// its own bar, so there is never a second app bar with other commands.
pub struct Header {
    pub title: SharedString,
    pub subtitle: SharedString,
    pub actions: ButtonGroup,
}

impl Workspace {
    /// The account every section is about, and the way to another one: the
    /// page's switcher, in its bar.
    fn account_menu(&self, cx: &gpui_kit::App) -> Menu {
        let book = self.book.read(cx);
        let label = match book.current_account() {
            Some(account) => {
                let balance = format_money(book.summary(&account.id).balance, &account.currency);
                format!("{} · {balance}", account.name)
            }
            None => "All accounts".to_string(),
        };
        let current = book.current_account().cloned();
        // Both account-scoped actions need one account on screen to be about.
        let one_account = current.is_some();
        let all_selected = book.shows_all_accounts();
        let all_handle = self.book.clone();
        let all = Command::new("all-accounts", "All accounts")
            .icon(Lucide::Layers)
            .checked(all_selected)
            .on_trigger(move |_, cx| {
                all_handle.update(cx, |book, cx| book.select_account(None, cx))
            });
        let accounts: Vec<Command> = book
            .visible_accounts()
            .map(|account| {
                let balance = format_money(book.summary(&account.id).balance, &account.currency);
                let chosen = current.as_ref().is_some_and(|c| c.id == account.id);
                let (handle, id) = (self.book.clone(), account.id.clone());
                Command::new(
                    SharedString::from(format!("account-{}", hex_encode(&account.id))),
                    format!("{} · {balance}", account.name),
                )
                .checked(chosen)
                .on_trigger(move |_, cx| {
                    handle.update(cx, |book, cx| book.select_account(Some(&id), cx))
                })
            })
            .collect();
        let (add, edit, manage) = (self.book.clone(), self.book.clone(), self.book.clone());
        Menu::new(Command::new("account", label).icon(Lucide::Wallet))
            .choice()
            .title("Accounts")
            .command(all)
            .commands(accounts)
            .separator()
            .command(
                Command::new("new-transfer", "New transfer…")
                    .icon(Lucide::ArrowLeftRight)
                    .action(NewTransfer),
            )
            .command(
                Command::new("new-account", "New account…")
                    .icon(Lucide::Plus)
                    .on_trigger(move |window, cx| {
                        crate::accounts::open_account_dialog(&add, None, window, cx)
                    }),
            )
            .command(
                Command::new("edit-account", "Edit account…")
                    .icon(Lucide::Pencil)
                    .disabled(!one_account)
                    .on_trigger(move |window, cx| {
                        crate::accounts::open_account_dialog(&edit, current.clone(), window, cx)
                    }),
            )
            .command(
                // What the balance is made of, and the one amount a person
                // knows: what the account holds now.
                Command::new("balance-details", "Balance details…")
                    .icon(Lucide::Scale)
                    .action(OpenBalance)
                    .disabled(!one_account),
            )
            .command(
                Command::new("manage-accounts", "Accounts…")
                    .icon(Lucide::Wallet)
                    .on_trigger(move |window, cx| {
                        crate::accounts::open_accounts(&manage, window, cx)
                    }),
            )
    }

    /// Expenses or income: one switch for all three sections.
    fn mode_switch(&self, cx: &mut Context<Self>) -> Tabs {
        let workspace = cx.entity().downgrade();
        Mode::ALL
            .iter()
            .fold(Tabs::new("mode", self.mode.noun()), |tabs, mode| {
                tabs.tab(mode.noun(), mode.title())
            })
            .on_change(move |key, _, cx| {
                if let Some(mode) = Mode::ALL
                    .into_iter()
                    .find(|mode| mode.noun() == key.as_ref())
                {
                    workspace
                        .update(cx, |this, cx| this.set_mode(mode, cx))
                        .ok();
                }
            })
    }

    /// What the window's header shows for the place that is up: a section's
    /// title, what it holds, and its commands strung together as one group.
    ///
    /// Only a section's root page on a window with room for a rail or a
    /// sidebar uses it. A compact window has no room for a rich header over
    /// its page, so the page draws its own bar (with its primary command);
    /// and a page over a section (records, an account) owns its bar together
    /// with its own commands. In both cases there is one app bar, not two.
    pub fn header(&self, window: &gpui_kit::Window, cx: &gpui_kit::App) -> Option<Header> {
        let env = Env::of(window, cx);
        let Place::Section(section) = self.place(cx) else {
            return None;
        };
        if env.is_touch() || env.is_compact() {
            return None;
        }
        let busy = self.book.read(cx).is_busy();
        let detail = match section {
            Section::Transactions => self.transactions.read(cx).detail(cx),
            Section::Categories => self.categories.read(cx).detail(cx),
            Section::Charts => self.charts.read(cx).detail(cx),
            Section::Tags => self.tags.read(cx).detail(cx),
        };
        // What the page offers besides its group: behind "More".
        let more = Menu::new(Command::new("more", "More").icon(Lucide::Ellipsis))
            .command(
                Command::new("edit", "Open record")
                    .icon(Lucide::Pencil)
                    .disabled(!self.can_edit(cx))
                    .action(EditRecord),
            )
            .command(
                Command::new("import-csv", "Import CSV…")
                    .disabled(busy)
                    .action(ImportCsv),
            )
            .command(
                Command::new("export-csv", "Export CSV…")
                    .disabled(busy)
                    .action(ExportCsv),
            )
            .separator();
        let account = {
            // The leading half of the split is the account's balance; with
            // every account on screen there is no one balance to open, so it
            // is disabled while the caret still opens the list.
            let disabled = self.book.read(cx).current_account().is_none();
            self.account_menu(cx).button_action(OpenBalance, disabled)
        };
        let actions = ButtonGroup::new("header-actions")
            // What the page is about, and the accounts it can switch to.
            .split(account)
            .command(
                Command::new("new-transfer", "New transfer")
                    .icon(Lucide::ArrowLeftRight)
                    .action(NewTransfer),
            )
            .icon(
                Command::new("sync", "Sync")
                    .icon(Lucide::RefreshCw)
                    .disabled(busy)
                    .action(SyncNow),
            )
            .icon(
                Command::new("settings", "Settings")
                    .icon(Lucide::Settings)
                    .action(OpenSettings),
            )
            .menu(more);
        Some(Header {
            title: section.title().into(),
            subtitle: detail.into(),
            actions,
        })
    }

    fn new_label(&self, cx: &gpui_kit::App) -> String {
        match (self.place(cx), self.screen) {
            (Place::Records(mode, _), _) => format!("New {}…", mode.noun()),
            (_, Section::Categories) => "New category…".to_string(),
            (_, Section::Tags) => "New tag…".to_string(),
            (_, Section::Transactions | Section::Charts) => format!("New {}…", self.mode.noun()),
        }
    }

    /// "New" on the page that is up: the page's one primary command.
    fn new_command(&self, cx: &gpui_kit::App) -> Command {
        Command::new("new", self.new_label(cx))
            .icon(Lucide::Plus)
            .primary()
            .action(NewRecord)
    }

    /// What the page offers besides "new". Each is the same action as its
    /// key, so a button, a menu item and a shortcut cannot disagree.
    fn commands(&self, cx: &mut Context<Self>) -> Vec<Command> {
        let busy = self.book.read(cx).is_busy();
        let mut commands = vec![
            Command::new("sync", "Sync")
                .icon(Lucide::RefreshCw)
                .disabled(busy)
                .action(SyncNow),
            Command::new("settings", "Settings…")
                .icon(Lucide::Settings)
                .action(OpenSettings),
        ];
        if self.screen == Section::Transactions {
            commands.push(
                Command::new("edit", "Open record")
                    .icon(Lucide::Pencil)
                    .overflow()
                    .disabled(!self.can_edit(cx))
                    .action(EditRecord),
            );
        }
        commands.extend([
            Command::new("import-csv", "Import CSV…")
                .overflow()
                .disabled(busy)
                .action(ImportCsv),
            Command::new("export-csv", "Export CSV…")
                .overflow()
                .disabled(busy)
                .action(ExportCsv),
        ]);
        commands
    }

    /// The page of a place: a screen, or the records of a category or a
    /// tag.
    fn render_place(
        &self,
        place: &Place,
        page: Page,
        env: Env,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match place {
            Place::Section(section) => self.render_page(*section, env, cx),
            Place::Records(mode, filter) => self.render_records(*mode, filter, page, env, cx),
            Place::Account(id) => self.render_account(id, page, env, cx),
        }
    }

    /// The page of one account: its balance, what the balance is made of, and
    /// the amount it holds now — the one figure a person thinks in.
    fn render_account(
        &self,
        id: &[u8],
        page: Page,
        env: Env,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(view) = self.account_page.clone() else {
            return gpui_kit::Empty.into_any_element();
        };
        let book = self.book.read(cx);
        let account = book.account(id).cloned();
        let title = account
            .as_ref()
            .map(|account| account.name.clone())
            .unwrap_or_else(|| "Account".to_string());
        let detail = view.read(cx).detail(cx);
        let edit = {
            let (book, account) = (self.book.clone(), account);
            Command::new("edit-account", "Edit account…")
                .icon(Lucide::Pencil)
                .on_trigger(move |window, cx| {
                    crate::accounts::open_account_dialog(&book, account.clone(), window, cx)
                })
        };
        // The page is about one amount; recording a new record belongs to the
        // screens that list records, and to the account menu.
        let commands = vec![edit];
        let scale = cx.scale();
        Screen::new("account", title)
            .subtitle(detail)
            .up(page.up())
            .commands(commands)
            .scrolls(true)
            .content(
                div()
                    .w_full()
                    .when(!env.is_compact(), |area| area.px(scale.space_l))
                    .child(view),
            )
            .into_any_element()
    }

    /// The records of one category or one tag: its name over them, the way
    /// back, and the way to change it.
    fn render_records(
        &self,
        mode: Mode,
        filter: &Filter,
        page: Page,
        env: Env,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(view) = self
            .records
            .clone()
            .filter(|view| view.read(cx).filter() == Some(filter))
        else {
            return gpui_kit::Empty.into_any_element();
        };
        let book = self.book.read(cx);
        let (item, noun) = match filter {
            Filter::Category(id) => (book.category(mode, id), "category"),
            Filter::Tag(id) => (book.tag(mode, id), "tag"),
        };
        let title = item
            .as_ref()
            .map(|item| item.name.clone())
            .unwrap_or_else(|| "Deleted".into());
        let detail = view.read(cx).detail(cx);
        let subtitle = match detail.is_empty() {
            true => format!("{} {noun}", capitalised(mode.noun())),
            false => format!("{} {noun} · {detail}", capitalised(mode.noun())),
        };
        let handle = self.book.clone();
        let is_tag = matches!(filter, Filter::Tag(_));
        let editing = item.clone();
        let edit = Command::new("edit-filter", format!("Edit {noun}…"))
            .icon(Lucide::Pencil)
            .disabled(item.is_none())
            .on_trigger(move |window, cx| match (&editing, is_tag) {
                (Some(item), true) => crate::categories::open_tag_dialog(
                    &handle,
                    mode,
                    Some(item.clone()),
                    window,
                    cx,
                ),
                (Some(item), false) => crate::categories::open_category_dialog(
                    &handle,
                    mode,
                    Some(item.clone()),
                    window,
                    cx,
                ),
                (None, _) => {}
            });
        let kind = match is_tag {
            true => crate::categories::Kind::Tag,
            false => crate::categories::Kind::Category,
        };
        let hidden = item.as_ref().is_some_and(|item| item.hidden);
        let (handle, target) = (self.book.clone(), item.clone());
        let hide = Command::new(
            "hide-filter",
            match hidden {
                true => format!("Show {noun}"),
                false => format!("Hide {noun}"),
            },
        )
        .icon(match hidden {
            true => Lucide::Eye,
            false => Lucide::EyeOff,
        })
        .overflow()
        .disabled(item.is_none())
        .on_trigger(move |window, cx| {
            let Some(item) = &target else { return };
            let state = match hidden {
                true => money_core::models::CategoryState::Visible,
                false => money_core::models::CategoryState::Hidden,
            };
            let done = handle.update(cx, |book, cx| match kind {
                crate::categories::Kind::Tag => book.set_tag_state(mode, &item.id, state, cx),
                crate::categories::Kind::Category => {
                    book.set_category_state(mode, &item.id, state, cx)
                }
            });
            if let Err(error) = done {
                fiber::Notice::error(error).push(window, cx);
            }
        });
        let (handle, target) = (self.book.clone(), item.clone());
        let delete = Command::new("delete-filter", format!("Delete {noun}…"))
            .icon(Lucide::Trash)
            .overflow()
            .destructive()
            .disabled(item.is_none())
            .on_trigger(move |window, cx| {
                if let Some(item) = &target {
                    crate::categories::open_delete_dialog(
                        &handle,
                        mode,
                        kind,
                        item.clone(),
                        window,
                        cx,
                    );
                }
            });
        let mut commands = vec![
            edit,
            hide,
            delete,
            Command::new("edit", "Open record")
                .icon(Lucide::Pencil)
                .overflow()
                .disabled(!view.read(cx).has_selection(cx))
                .action(EditRecord),
        ];
        if env.is_compact() {
            commands.push(self.new_command(cx));
        }
        let scale = cx.scale();
        Screen::new("records", title)
            .subtitle(subtitle)
            .up(page.up())
            .commands(commands)
            .scrolls(false)
            .content(
                div()
                    .size_full()
                    .when(!env.is_compact(), |area| area.px(scale.space_l))
                    .child(view),
            )
            .into_any_element()
    }

    /// The page of a section, with the mode over its content.
    fn render_page(&self, section: Section, env: Env, cx: &mut Context<Self>) -> AnyElement {
        let scale = cx.scale();
        let (detail, view, scrolls): (String, AnyElement, bool) = match section {
            Section::Transactions => (
                self.transactions.read(cx).detail(cx),
                self.transactions.clone().into_any_element(),
                false,
            ),
            Section::Categories => (
                self.categories.read(cx).detail(cx),
                self.categories.clone().into_any_element(),
                true,
            ),
            Section::Charts => (
                self.charts.read(cx).detail(cx),
                self.charts.clone().into_any_element(),
                true,
            ),
            Section::Tags => (
                self.tags.read(cx).detail(cx),
                self.tags.clone().into_any_element(),
                true,
            ),
        };
        // The tabs sit on the window's surface at the top of the page; the
        // tab that is up continues into the content under it.
        let mode = div().w_full().flex_none().child(self.mode_switch(cx));
        let content = column()
            .w_full()
            .when(!scrolls, |content| content.size_full())
            .child(mode)
            .child(
                div()
                    .w_full()
                    .pt(scale.space_s)
                    .when(!env.is_compact(), |area| area.px(scale.space_l))
                    .when(!scrolls, |area| area.flex_1().min_h_0())
                    .child(view),
            );
        let syncing = self.book.read(cx).is_syncing();
        let page = Screen::new(section.name(), section.title())
            .subtitle(detail)
            .root(true)
            // The window's rich header owns the title and commands where it is
            // drawn; a compact window has no room for it, so the page draws
            // its own bar, primary command included.
            .header(env.is_compact())
            .switcher(self.account_menu(cx))
            .banner(syncing.then(|| {
                Banner::new("syncing", "Syncing with the sync storage…").icon(Lucide::RefreshCw)
            }))
            .commands(self.commands(cx))
            .scrolls(scrolls)
            .content(content);
        // A transfer is the second thing a ledger does, and on the main
        // screen it stays within a thumb's reach: Material's small FAB over
        // "new" on a phone, a button in the bar on a pointer.
        let page = match section {
            Section::Transactions => page.secondary(
                Command::new("new-transfer", "New transfer…")
                    .icon(Lucide::ArrowLeftRight)
                    .action(NewTransfer),
            ),
            Section::Categories | Section::Charts | Section::Tags => page,
        };
        // With room for a rail or a sidebar, "new" heads it; on a compact
        // window it is the page's own, its FAB or its button.
        if env.is_compact() {
            page.command(self.new_command(cx)).into_any_element()
        } else {
            page.into_any_element()
        }
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let env = Env::of(window, cx);
        self.width = env.width();
        let this = cx.entity();
        let workspace = cx.entity().downgrade();
        let sections = Section::ALL
            .into_iter()
            .fold(
                Destinations::new("navigation", self.screen.name()),
                |sections, section| {
                    sections.destination(Destination::new(
                        section.name(),
                        section.title(),
                        section.icon(),
                    ))
                },
            )
            .primary(self.new_command(cx))
            .content_gutter(false)
            .expanded(self.rail_expanded)
            .nav_width(self.nav_width)
            .on_resize({
                let workspace = workspace.clone();
                move |width, _, cx| {
                    workspace
                        .update(cx, |this, cx| this.set_nav_width(width, cx))
                        .ok();
                }
            })
            .on_select(move |key, _, cx| {
                if let Some(section) = Section::ALL.into_iter().find(|s| s.name() == key.as_ref()) {
                    workspace.update(cx, |this, cx| this.show(section, cx)).ok();
                }
            });
        let bar = sections.bar(window, cx);
        let pages = Navigator::new("pages", &self.navigator, move |place, page, window, cx| {
            let env = Env::of(window, cx);
            this.update(cx, |this, cx| this.render_place(place, page, env, cx))
        })
        .bar(bar);
        let content = sections.content(pages);

        div()
            .id("workspace")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .on_action(
                cx.listener(|this, _: &ShowTransactions, _, cx| {
                    this.show(Section::Transactions, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ShowCategories, _, cx| this.show(Section::Categories, cx)),
            )
            .on_action(cx.listener(|this, _: &ShowCharts, _, cx| this.show(Section::Charts, cx)))
            .on_action(cx.listener(|this, _: &ShowTags, _, cx| this.show(Section::Tags, cx)))
            .on_action(cx.listener(|this, _: &GoBack, _, cx| this.go_back(cx)))
            .on_action(cx.listener(|this, _: &ToggleMode, _, cx| this.toggle_mode(cx)))
            .on_action(cx.listener(|this, _: &NewRecord, window, cx| this.new_record(window, cx)))
            .on_action(cx.listener(|this, _: &EditRecord, window, cx| this.edit_record(window, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, window, cx| {
                this.step_selection(false, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &SelectNext, window, cx| {
                    this.step_selection(true, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &NewTransfer, window, cx| this.new_transfer(window, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenBalance, _, cx| this.open_balance_of_current(cx)))
            .on_action(cx.listener(|this, _: &SetBalance, window, cx| {
                this.set_balance_of_current(window, cx)
            }))
            .on_action(cx.listener(|this, _: &SyncNow, window, cx| this.sync_now(window, cx)))
            .on_action(
                cx.listener(|this, _: &ImportCsv, window, cx| this.csv_file(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ExportCsv, window, cx| this.csv_file(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleRail, _, cx| this.toggle_rail(cx)))
            .on_action(
                cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)),
            )
            .child(content)
    }
}

/// "Expense" from "expense".
fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
