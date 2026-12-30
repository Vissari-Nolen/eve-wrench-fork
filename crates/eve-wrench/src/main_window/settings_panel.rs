use eve_wrench_core::autosync::startup;
use eve_wrench_core::copy::COPY_GROUPS;
use eve_wrench_core::updates::{APP_VERSION, is_preview_version};
use eve_wrench_core::{AppData, SettingsKind};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

use super::MainView;
use crate::LOCALES;
use crate::store::Store;
use crate::ui::{self, StyleExt as _};

// Contents of the settings popover in the title bar.
pub struct SettingsPanel {
    store: Entity<Store>,
    main: WeakEntity<MainView>,
    // Read once and after each change: on Windows it asks the registry
    run_at_sign_in: bool,
    _subscription: Subscription,
}

impl SettingsPanel {
    pub fn new(main: WeakEntity<MainView>, cx: &mut Context<Self>) -> Self {
        let store = Store::global(cx);
        let subscription = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            main,
            run_at_sign_in: cfg!(target_os = "windows") && startup::is_set(),
            _subscription: subscription,
        }
    }

    fn on_main(
        &self,
        f: impl Fn(&mut MainView, &mut Window, &mut Context<MainView>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let main = self.main.clone();
        move |_, window, cx| {
            main.update(cx, |this, cx| f(this, window, cx)).ok();
        }
    }

    fn section(title: String, cx: &App) -> Div {
        ui::section_header(cx).child(ui::section_title(title))
    }

    fn row(cx: &App) -> Div {
        h_flex()
            .px_4()
            .py_2p5()
            .gap_3()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.6))
    }

    // Name of the main account or character as scanned, or its id when it
    // has no settings file here.
    fn main_name(data: Option<&AppData>, kind: SettingsKind, id: Option<&str>) -> Option<String> {
        let id = id?;
        let name = data
            .into_iter()
            .flat_map(|data| data.entries())
            .find(|e| e.kind == kind && e.id == id)
            .map(|e| e.display_name.clone());
        Some(name.unwrap_or_else(|| id.to_string()))
    }

    fn render_auto_sync(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let store = self.store.read(cx);
        let sync = store.config().auto_sync.clone();
        let data = store.data();
        let muted = cx.theme().muted_foreground;
        let hover = cx.theme().muted.opacity(0.6);

        let account = Self::main_name(
            data.as_deref(),
            SettingsKind::User,
            sync.source_account.as_deref(),
        );
        let character = Self::main_name(
            data.as_deref(),
            SettingsKind::Char,
            sync.source_character.as_deref(),
        );
        let mains = if account.is_none() && character.is_none() {
            div()
                .text_color(muted)
                .child(t!("autoSyncPanel.mainNotSet").to_string())
        } else {
            let line = |label: String, name: Option<String>| {
                h_flex()
                    .gap_1()
                    .min_w_0()
                    .child(div().flex_none().child(format!("{label}:")))
                    .child(match name {
                        Some(name) => div().truncate().child(name),
                        None => div()
                            .truncate()
                            .text_color(muted)
                            .child(t!("autoSyncPanel.notSet").to_string()),
                    })
            };
            v_flex()
                .flex_1()
                .min_w_0()
                .child(line(t!("autoSyncPanel.mainAccount").to_string(), account))
                .child(line(
                    t!("autoSyncPanel.mainCharacter").to_string(),
                    character,
                ))
        };

        let mut groups = v_flex()
            .id("auto-sync-groups")
            .max_h(px(200.))
            .overflow_y_scroll()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.6));
        for (kind, title) in [
            (SettingsKind::User, t!("autoSyncPanel.accountGroups")),
            (SettingsKind::Char, t!("autoSyncPanel.characterGroups")),
        ] {
            let included = sync.included_groups(kind);
            groups = groups.child(
                div()
                    .px_4()
                    .pt_1p5()
                    .pb_0p5()
                    .text_xs()
                    .font_medium()
                    .text_color(muted)
                    .child(title.to_string()),
            );
            for group in COPY_GROUPS.iter().filter(|g| g.applies_to(kind)) {
                let id = group.id;
                let main = self.main.clone();
                groups = groups.child(
                    h_flex()
                        .id(SharedString::from(format!("auto-sync-row-{kind:?}-{id}")))
                        .px_4()
                        .py_1()
                        .hover(move |s| s.bg(hover))
                        .child(
                            Checkbox::new(SharedString::from(format!("auto-sync-{kind:?}-{id}")))
                                .small()
                                .label(t!(format!("copyGroups.{}", id)).to_string())
                                .checked(included.contains(&id))
                                .on_change(move |checked: &bool, _, cx| {
                                    let checked = *checked;
                                    main.update(cx, |this, cx| {
                                        this.set_auto_sync_group(kind, id, checked, cx)
                                    })
                                    .ok();
                                }),
                        ),
                );
            }
        }

        let main = self.main.clone();
        v_flex()
            .child(Self::section(t!("autoSyncPanel.title").to_string(), cx))
            .child(
                Self::row(cx)
                    .child(
                        div()
                            .flex_1()
                            .child(t!("autoSyncPanel.syncAutomatically").to_string()),
                    )
                    .child(
                        Switch::new("auto-sync")
                            .small()
                            .checked(sync.enabled)
                            .on_change(move |_, _, cx| {
                                main.update(cx, |this, cx| this.toggle_auto_sync(cx)).ok();
                            }),
                    ),
            )
            .child(Self::row(cx).text_xs().child(mains))
            .child(groups)
            .child(
                Self::row(cx)
                    .child(
                        Button::new("auto-sync-now")
                            .outline()
                            .small()
                            .flex_1()
                            .icon(IconName::RefreshCw)
                            .label(t!("autoSyncPanel.syncNow").to_string())
                            .on_click(self.on_main(|this, window, cx| this.sync_now(window, cx))),
                    )
                    .child(
                        Button::new("auto-sync-undo")
                            .outline()
                            .small()
                            .flex_1()
                            .icon(IconName::RotateCcw)
                            .label(t!("autoSyncPanel.undoLastSync").to_string())
                            .on_click(
                                self.on_main(|this, window, cx| this.undo_last_sync(window, cx)),
                            ),
                    ),
            )
            .when(cfg!(target_os = "windows"), |this| {
                let main = self.main.clone();
                this.child(
                    Self::row(cx)
                        .child(
                            div()
                                .flex_1()
                                .child(t!("autoSyncPanel.runAtSignIn").to_string()),
                        )
                        .child(
                            Switch::new("auto-sync-sign-in")
                                .small()
                                .checked(self.run_at_sign_in)
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    let checked = *checked;
                                    if let Ok(set) = main.update(cx, |main, cx| {
                                        main.set_run_at_sign_in(checked, window, cx)
                                    }) {
                                        this.run_at_sign_in = set;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
            })
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.store.read(cx).config().clone();
        let muted = cx.theme().muted_foreground;
        let current_locale = rust_i18n::locale().to_string();
        let locale_index = LOCALES
            .iter()
            .position(|(code, _)| *code == current_locale)
            .unwrap_or(0);
        let main = self.main.clone();

        let folder = match &config.custom_eve_path {
            Some(path) => div().truncate().child(path.clone()),
            None => div()
                .text_color(muted)
                .child(t!("settings.defaultLocation").to_string()),
        };

        let mut version = format!("EVE Wrench {}", APP_VERSION);
        if is_preview_version(APP_VERSION) {
            version = format!("{} · {}", version, t!("titleBar.preview"));
        }

        v_flex()
            .w(px(320.))
            .text_sm()
            .child(Self::section(
                t!("settings.eveSettingsFolder").to_string(),
                cx,
            ))
            .child(
                Self::row(cx)
                    .child(div().flex_1().min_w_0().text_xs().child(folder))
                    .child(
                        Button::new("change-folder")
                            .outline()
                            .xsmall()
                            .icon(IconName::FolderOpen)
                            .label(t!("settings.change").to_string())
                            .on_click(self.on_main(|this, window, cx| {
                                this.select_custom_eve_path(window, cx)
                            })),
                    )
                    .when(config.custom_eve_path.is_some(), |this| {
                        this.child(
                            Button::new("reset-folder")
                                .ghost()
                                .xsmall()
                                .icon(IconName::RotateCcw)
                                .tooltip(t!("settings.resetToDefault").to_string())
                                .on_click(self.on_main(|this, window, cx| {
                                    this.clear_custom_eve_path(window, cx)
                                })),
                        )
                    }),
            )
            .child(Self::section(t!("settings.backups").to_string(), cx))
            .child(
                Self::row(cx)
                    .child(div().flex_1().child(t!("settings.autoBackup").to_string()))
                    .child(
                        Switch::new("auto-backup")
                            .small()
                            .checked(config.auto_backup)
                            .on_change(move |_, _, cx| {
                                main.update(cx, |this, cx| this.toggle_auto_backup(cx)).ok();
                            }),
                    ),
            )
            .child(self.render_auto_sync(cx))
            .child(Self::section(t!("settings.language").to_string(), cx))
            .child(Self::row(cx).child(ui::segmented(
                "language",
                LOCALES.iter().map(|(_, name)| *name),
                Some(locale_index),
                {
                    let main = self.main.clone();
                    move |index, _, cx| {
                        if let Some((code, _)) = LOCALES.get(index) {
                            main.update(cx, |this, cx| this.set_locale(code, cx)).ok();
                        }
                    }
                },
                cx,
            )))
            .child(Self::section(
                format!(
                    "{} / {}",
                    t!("importExport.import"),
                    t!("importExport.export")
                ),
                cx,
            ))
            .child(
                Self::row(cx)
                    .child(
                        Button::new("export-settings")
                            .outline()
                            .small()
                            .flex_1()
                            .icon(IconName::Download)
                            .label(t!("importExport.export").to_string())
                            .on_click(
                                self.on_main(|this, window, cx| this.export_settings(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("import-settings")
                            .outline()
                            .small()
                            .flex_1()
                            .icon(IconName::Upload)
                            .label(t!("importExport.import").to_string())
                            .on_click(
                                self.on_main(|this, window, cx| this.import_settings(window, cx)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_2p5()
                    .gap_3()
                    .bg(cx.theme().muted.opacity(0.35))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(muted)
                            .font_medium()
                            .child(version),
                    )
                    .child(
                        Button::new("check-updates")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .label(t!("update.checkForUpdates").to_string())
                            .on_click(
                                self.on_main(|this, window, cx| this.check_for_updates(window, cx)),
                            ),
                    ),
            )
    }
}
