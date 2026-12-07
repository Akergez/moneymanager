//! The commands that have a keyboard form.
//!
//! Each is one action whether it comes from a key, a button or a menu, so the
//! entry points cannot disagree about what it does.

gpui_kit::actions!(
    money_manager,
    [
        Quit,
        ShowTransactions,
        ShowCategories,
        ShowCharts,
        ShowTags,
        GoBack,
        ToggleMode,
        NewRecord,
        EditRecord,
        SelectPrevious,
        SelectNext,
        NewTransfer,
        OpenBalance,
        SetBalance,
        ImportCsv,
        ExportCsv,
        SyncNow,
        OpenSettings,
        ToggleRail
    ]
);

/// The key context the workspace's shortcuts live in.
pub const CONTEXT: &str = "Workspace";
