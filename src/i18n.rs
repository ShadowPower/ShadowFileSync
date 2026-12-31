//! Zero-dependency compile-time embedded internationalization (i18n) engine.
//!
//! Supports Simplified Chinese (`ZhCn`), English (`En`), Traditional Chinese
//! (`ZhTw`), and Japanese (`Ja`), with instant runtime switching via an atomic
//! global state and automatic OS locale detection.
mod desktop;

use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::Display,
    sync::{
        LazyLock,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum Language {
    #[default]
    Auto,
    ZhCn,
    En,
    ZhTw,
    Ja,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Resolved {
    ZhCn = 0,
    En = 1,
    ZhTw = 2,
    Ja = 3,
}

impl Language {
    pub fn options() -> [(Self, &'static str); 5] {
        [
            (Self::Auto, tr("跟随系统")),
            (Self::ZhCn, "简体中文"),
            (Self::En, "English"),
            (Self::ZhTw, "繁體中文"),
            (Self::Ja, "日本語"),
        ]
    }

    pub fn resolve(self) -> Resolved {
        match self {
            Self::Auto => detect_system(),
            Self::ZhCn => Resolved::ZhCn,
            Self::En => Resolved::En,
            Self::ZhTw => Resolved::ZhTw,
            Self::Ja => Resolved::Ja,
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Resolved::ZhCn as u8);

pub fn set(lang: Language) {
    CURRENT.store(lang.resolve() as u8, Relaxed);
}

pub fn current() -> Resolved {
    match CURRENT.load(Relaxed) {
        1 => Resolved::En,
        2 => Resolved::ZhTw,
        3 => Resolved::Ja,
        _ => Resolved::ZhCn,
    }
}

pub fn locale() -> cpui::Locale {
    match current() {
        Resolved::ZhCn => cpui::Locale::zh_cn(),
        Resolved::ZhTw => cpui::Locale::zh_tw(),
        Resolved::En => cpui::Locale::en(),
        Resolved::Ja => cpui::Locale::ja(),
    }
}

pub fn cjk_tag() -> Option<&'static str> {
    match current() {
        Resolved::ZhCn => Some("zh-CN"),
        Resolved::En => None,
        Resolved::ZhTw => Some("zh-TW"),
        Resolved::Ja => Some("ja-JP"),
    }
}

fn parse_locale(raw: &str) -> Option<Resolved> {
    let tag = raw.trim().split('.').next()?.split('@').next()?;
    if tag.is_empty() || tag.eq_ignore_ascii_case("C") || tag.eq_ignore_ascii_case("POSIX") {
        return None;
    }
    let norm = tag.to_ascii_lowercase().replace('-', "_");
    if norm.starts_with("zh_tw")
        || norm.starts_with("zh_hk")
        || norm.starts_with("zh_mo")
        || norm.starts_with("zh_hant")
    {
        return Some(Resolved::ZhTw);
    }
    if norm.starts_with("zh") {
        return Some(Resolved::ZhCn);
    }
    if norm.starts_with("ja") {
        return Some(Resolved::Ja);
    }
    if norm.starts_with("en") {
        return Some(Resolved::En);
    }
    Some(Resolved::En)
}

fn detect_system() -> Resolved {
    if cfg!(test) {
        return Resolved::ZhCn;
    }
    for key in ["SFS_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key)
            && let Some(resolved) = parse_locale(&val)
        {
            return resolved;
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
        // SAFETY: Win32 query with no pointer arguments.
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        let primary = lang_id & 0x03ff;
        let sub = (lang_id >> 10) & 0x3f;
        match (primary, sub) {
            (0x04, 0x01 | 0x03 | 0x05) => Resolved::ZhTw,
            (0x04, _) => Resolved::ZhCn,
            (0x11, _) => Resolved::Ja,
            _ => Resolved::En,
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(locale) = macos_preferred_locale()
            && let Some(resolved) = parse_locale(&locale)
        {
            return resolved;
        }
        Resolved::ZhCn
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Resolved::ZhCn
    }
}

#[cfg(target_os = "macos")]
fn macos_preferred_locale() -> Option<String> {
    use std::ffi::{CStr, c_char, c_void};
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
        fn CFStringGetCString(
            s: *const c_void,
            buf: *mut c_char,
            buf_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }
    unsafe {
        let arr = CFLocaleCopyPreferredLanguages();
        if arr.is_null() {
            return None;
        }
        let mut out = None;
        if CFArrayGetCount(arr) > 0 {
            let first = CFArrayGetValueAtIndex(arr, 0);
            if !first.is_null() {
                let mut buf = [0u8; 64];
                if CFStringGetCString(
                    first,
                    buf.as_mut_ptr() as *mut c_char,
                    buf.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                ) != 0
                {
                    let s = CStr::from_ptr(buf.as_ptr() as *const c_char)
                        .to_string_lossy()
                        .into_owned();
                    if !s.is_empty() {
                        out = Some(s);
                    }
                }
            }
        }
        CFRelease(arr);
        out
    }
}

type Entry = (&'static str, &'static str, &'static str, &'static str);

// Canonical Simplified Chinese key -> (English, Traditional Chinese, Japanese).
const DICT: &[Entry] = &[
    // Navigation & Sidebar
    ("任务", "Tasks", "任務", "タスク"),
    ("同步任务", "Sync Tasks", "同步任務", "同期タスク"),
    ("新建", "New", "新增", "新規"),
    ("新建任务", "New Task", "新增任務", "新規タスク"),
    ("导入任务", "Import Tasks", "匯入任務", "タスクをインポート"),
    (
        "实时监视",
        "Real-Time Watch",
        "即時監視",
        "リアルタイム監視",
    ),
    ("命令监视", "Command Watch", "命令監視", "コマンド監視"),
    ("历史版本", "Version History", "歷史版本", "バージョン履歴"),
    ("运行日志", "Run Logs", "執行日誌", "実行ログ"),
    ("偏好设置", "Preferences", "偏好設定", "環境設定"),
    ("本地同步", "Local Sync", "本機同步", "ローカル"),
    ("远程同步", "Remote Sync", "遠端同步", "リモート"),
    ("帮助", "Help", "說明", "ヘルプ"),
    (
        "筛选任务或路径",
        "Filter tasks or paths",
        "篩選任務或路徑",
        "タスク・パスを絞り込み",
    ),
    // Folder panes
    (
        "选择左侧文件夹",
        "Choose Left Folder",
        "選擇左側資料夾",
        "左フォルダを選択",
    ),
    (
        "选择右侧文件夹",
        "Choose Right Folder",
        "選擇右側資料夾",
        "右フォルダを選択",
    ),
    (
        "松开以填入路径",
        "Drop to set path",
        "放開以填入路徑",
        "ドロップしてパスを設定",
    ),
    (
        "输入路径，或拖入文件夹",
        "Enter a path or drop a folder",
        "輸入路徑，或拖入資料夾",
        "パスを入力またはフォルダをドロップ",
    ),
    (
        "补全第 {0} 组路径",
        "Set paths for pair {0}",
        "補齊第 {0} 組路徑",
        "ペア {0} のパスを設定",
    ),
    // Empty workspace
    (
        "暂无同步任务",
        "No Sync Tasks Yet",
        "尚無同步任務",
        "同期タスクがありません",
    ),
    ("选择文件夹", "Select Folders", "選擇資料夾", "フォルダ選択"),
    ("比较差异", "Compare", "比較差異", "差分を比較"),
    ("确认同步", "Confirm Sync", "確認同步", "同期を確認"),
    // Header & Primary actions
    ("管理任务", "Manage Task", "管理任務", "タスク管理"),
    ("任务设置", "Task Settings", "任務設定", "タスク設定"),
    ("托盘", "Tray", "系統匣", "トレイ"),
    ("暂停", "Pause", "暫停", "一時停止"),
    ("继续", "Resume", "繼續", "再開"),
    ("停止", "Stop", "停止", "停止"),
    ("就绪", "Ready", "就緒", "準備完了"),
    (
        "重命名、颜色与提醒",
        "Rename, Color & Reminder",
        "重新命名、顏色與提醒",
        "名前・色・通知",
    ),
    ("复制任务", "Duplicate Task", "複製任務", "タスクを複製"),
    ("合并任务…", "Merge Tasks…", "合併任務…", "タスクを統合…"),
    (
        "导出任务（JSON）",
        "Export Task (JSON)",
        "匯出任務（JSON）",
        "タスクをエクスポート (JSON)",
    ),
    (
        "导出到 FreeFileSync",
        "Export to FreeFileSync",
        "匯出至 FreeFileSync",
        "FreeFileSync へエクスポート",
    ),
    (
        "上次同步报告",
        "Last Sync Report",
        "上次同步報告",
        "前回の同期レポート",
    ),
    ("删除任务", "Delete Task", "刪除任務", "タスクを削除"),
    // Folder pair bar & footer
    ("左侧文件夹", "Left Folder", "左側資料夾", "左フォルダ"),
    ("右侧文件夹", "Right Folder", "右側資料夾", "右フォルダ"),
    (
        "输入或拖入左侧目录",
        "Enter or drop left folder",
        "輸入或拖入左側目錄",
        "左フォルダを入力またはドロップ",
    ),
    (
        "输入或拖入右侧目录",
        "Enter or drop right folder",
        "輸入或拖入右側目錄",
        "右フォルダを入力またはドロップ",
    ),
    ("远程", "Remote", "遠端", "リモート"),
    ("浏览", "Browse", "瀏覽", "参照"),
    ("历史", "History", "歷史", "履歴"),
    (
        "交换左右路径",
        "Swap Left & Right",
        "交換左右路徑",
        "左右パスを入れ替え",
    ),
    (
        "展开全部组",
        "Expand All Pairs",
        "展開全部群組",
        "全ペアを展開",
    ),
    (
        "收起全部组",
        "Collapse Pairs",
        "收合全部群組",
        "全ペアを畳む",
    ),
    ("添加", "Add", "新增", "追加"),
    (
        "添加文件夹对",
        "Add Folder Pair",
        "新增資料夾對",
        "フォルダペアを追加",
    ),
    ("本组设置", "Pair Rules", "本組設定", "ペア設定"),
    ("比较", "Compare", "比較", "比較"),
    ("过滤", "Filter", "篩選", "フィルタ"),
    ("同步", "Sync", "同步", "同期"),
    ("保护", "Safety", "保護", "保護"),
    ("性能", "I/O", "效能", "性能"),
    ("单侧浏览", "Single-Side Browse", "單側瀏覽", "片側ブラウズ"),
    (
        "查看已排除项",
        "View Excluded",
        "檢視已排除項目",
        "除外項目を表示",
    ),
    // Results view & filters
    ("差异", "Differences", "差異", "差分"),
    ("操作", "Actions", "操作", "操作"),
    ("全部", "All", "全部", "すべて"),
    ("仅左侧", "Left Only", "僅左側", "左のみ"),
    ("仅右侧", "Right Only", "僅右側", "右のみ"),
    ("不同", "Different", "不同", "相違"),
    ("冲突", "Conflict", "衝突", "競合"),
    ("相同", "Equal", "相同", "一致"),
    ("向右", "To Right", "向右", "右へ"),
    ("向左", "To Left", "向左", "左へ"),
    ("删除", "Delete", "刪除", "削除"),
    ("跳过", "Skip", "略過", "スキップ"),
    ("文件", "Files", "檔案", "ファイル"),
    ("文件夹", "Folders", "資料夾", "フォルダ"),
    ("链接", "Links", "連結", "リンク"),
    ("已排除", "Excluded", "已排除", "除外済み"),
    ("目录", "Tree", "目錄", "ツリー"),
    (
        "搜索文件名或路径",
        "Search file name or path",
        "搜尋檔案名稱或路徑",
        "ファイル名またはパスを検索",
    ),
    (
        "仅同步可见项",
        "Sync Visible Only",
        "僅同步可見項目",
        "表示項目のみ同期",
    ),
    ("复制到", "Copy To", "複製到", "コピー先"),
    ("恢复建议", "Reset Action", "還原建議", "提案に戻す"),
    ("排除", "Excluded", "排除", "除外"),
    ("更名", "Rename", "更名", "名前変更"),
    ("移动", "Move", "移動", "移動"),
    ("删左", "Del Left", "刪左", "左削除"),
    ("删右", "Del Right", "刪右", "右削除"),
    ("更新", "Update", "更新", "更新"),
    (
        "永久排除到任务规则…",
        "Add Permanent Exclude Rule…",
        "永久排除至任務規則…",
        "除外ルールへ恒久追加…",
    ),
    (
        "打开左侧文件",
        "Open Left File",
        "開啟左側檔案",
        "左ファイルを開く",
    ),
    (
        "打开右侧文件",
        "Open Right File",
        "開啟右側檔案",
        "右ファイルを開く",
    ),
    (
        "打开左侧所在目录",
        "Reveal Left in Folder",
        "開啟左側所在目錄",
        "左のフォルダを開く",
    ),
    (
        "打开右侧所在目录",
        "Reveal Right in Folder",
        "開啟右側所在目錄",
        "右のフォルダを開く",
    ),
    (
        "复制相对路径",
        "Copy Relative Path",
        "複製相對路徑",
        "相対パスをコピー",
    ),
    (
        "复制左侧完整路径",
        "Copy Left Full Path",
        "複製左側完整路徑",
        "左のフルパスをコピー",
    ),
    (
        "复制右侧完整路径",
        "Copy Right Full Path",
        "複製右側完整路徑",
        "右のフルパスをコピー",
    ),
    (
        "文件属性",
        "File Properties",
        "檔案內容",
        "ファイルのプロパティ",
    ),
    ("左侧", "Left", "左側", "左"),
    ("右侧", "Right", "右側", "右"),
    (
        "此侧不存在",
        "Does not exist on this side",
        "此側不存在",
        "この側には存在しません",
    ),
    (
        "导出比较结果 CSV",
        "Export Comparison CSV",
        "匯出比較結果 CSV",
        "比較結果を CSV エクスポート",
    ),
    (
        "结果显示与搜索设置",
        "View & Search Options",
        "結果顯示與搜尋設定",
        "表示と検索の設定",
    ),
    // Overview tree
    ("目录概览", "Folder Overview", "目錄概覽", "フォルダ概要"),
    (
        "仅显示此目录范围",
        "Filter to This Folder",
        "僅顯示此目錄範圍",
        "このフォルダのみ表示",
    ),
    (
        "展开子目录",
        "Expand Subfolders",
        "展開子目錄",
        "サブフォルダを展開",
    ),
    (
        "收起子目录",
        "Collapse Subfolders",
        "收合子目錄",
        "サブフォルダを畳む",
    ),
    (
        "打开左侧目录",
        "Open Left Folder",
        "開啟左側目錄",
        "左フォルダを開く",
    ),
    (
        "打开右侧目录",
        "Open Right Folder",
        "開啟右側目錄",
        "右フォルダを開く",
    ),
    // Sync confirm & Power countdown
    (
        "确认同步计划",
        "Confirm Sync Plan",
        "確認同步計畫",
        "同期計画の確認",
    ),
    ("覆盖", "Overwrite", "覆寫", "上書き"),
    ("开始同步", "Start Sync", "開始同步", "同期を開始"),
    (
        "保存基准",
        "Save Baseline",
        "儲存基準",
        "ベースラインを保存",
    ),
    (
        "完成后动作",
        "Post-Sync Action",
        "完成後動作",
        "完了後の動作",
    ),
    ("无", "None", "無", "なし"),
    ("睡眠", "Sleep", "睡眠", "スリープ"),
    ("关机", "Shutdown", "關機", "シャットダウン"),
    ("退出", "Exit", "結束", "終了"),
    (
        "启动后最小化到托盘",
        "Minimize to tray on start",
        "啟動後最小化到系統匣",
        "開始時にトレイへ最小化",
    ),
    (
        "完成后自动关闭",
        "Auto-close on completion",
        "完成後自動關閉",
        "完了後に自動で閉じる",
    ),
    ("自动关闭", "Auto-close", "自動關閉", "自動終了"),
    (
        "常规同步不再显示此确认窗口",
        "Skip confirmation for routine syncs",
        "常規同步不再顯示此確認視窗",
        "通常の同期では確認を省略する",
    ),
    ("同步已完成", "Sync Complete", "同步已完成", "同期完了"),
    // Meter & Progress
    ("正在停止", "Stopping", "正在停止", "停止中"),
    (
        "正在等待原目录恢复",
        "Waiting for folder to return",
        "正在等待原目錄還原",
        "フォルダの復帰を待機中",
    ),
    ("暂停中", "Paused", "暫停中", "一時停止中"),
    (
        "正在等待目录锁释放",
        "Waiting for directory lock",
        "正在等待目錄鎖定釋放",
        "ディレクトリロック解除を待機中",
    ),
    (
        "正在检查目录",
        "Checking folders",
        "正在檢查目錄",
        "フォルダを確認中",
    ),
    ("等待重试", "Waiting to retry", "等待重試", "再試行を待機中"),
    (
        "检查文件与可用空间",
        "Preflight & disk space check",
        "檢查檔案與可用空間",
        "事前チェック・空き容量確認",
    ),
    (
        "核验与提交",
        "Verifying & committing",
        "核驗與提交",
        "検証と確定中",
    ),
    (
        "保存历史与清理版本",
        "Saving history & pruning versions",
        "儲存歷史與清理版本",
        "履歴保存・バージョン整理中",
    ),
    (
        "重新比较文件夹",
        "Re-comparing folders",
        "重新比較資料夾",
        "フォルダを再比較中",
    ),
    ("完成后", "After sync", "完成後", "完了後"),
    (
        "查看实时日志",
        "Show Live Log",
        "檢視即時日誌",
        "リアルタイムログを表示",
    ),
    ("收起日志", "Hide Log", "收合日誌", "ログを隠す"),
    // Settings pages & titles
    ("比较设置", "Comparison", "比較設定", "比較設定"),
    ("比较方式", "Comparison", "比較方式", "比較方法"),
    ("同步方向", "Sync Direction", "同步方向", "同期方向"),
    ("过滤规则", "Filters", "篩選規則", "フィルタ"),
    ("文件保护", "File Protection", "檔案保護", "ファイル保護"),
    (
        "校验与执行",
        "Execution & Verify",
        "校驗與執行",
        "検証と実行",
    ),
    ("执行选项", "Execution", "執行選項", "実行オプション"),
    (
        "字形更改在重启后生效",
        "Font changes apply on restart",
        "字形變更於重新啟動後生效",
        "フォントの変更は再起動後に反映されます",
    ),
    ("日志与通知", "Logs & Alerts", "日誌與通知", "ログと通知"),
    ("性能调优", "Performance", "效能調校", "パフォーマンス"),
    ("本组规则", "Pair Overrides", "本組規則", "ペア個別設定"),
    ("界面外观", "Appearance", "介面外觀", "外観"),
    ("提示音", "Sounds", "提示音", "サウンド"),
    ("邮件与确认", "Mail & Prompts", "郵件與確認", "メールと確認"),
    ("外部应用", "External Apps", "外部應用程式", "外部アプリ"),
    ("数据管理", "Data & History", "資料管理", "データ管理"),
    ("快捷键", "Shortcuts", "快速鍵", "ショートカット"),
    ("界面语言", "Interface Language", "介面語言", "表示言語"),
    (
        "语言切换立即生效，并自动匹配字体字形。",
        "Language changes take effect immediately and adjust CJK font glyphs.",
        "語言切換立即生效，並自動配對字型字形。",
        "言語の切り替えは即座に反映され、フォント字形も自動調整されます。",
    ),
    ("自动保存", "Autosave", "自動儲存", "自動保存"),
    ("应用设置", "Apply Settings", "套用設定", "設定を適用"),
    ("完成", "Done", "完成", "完了"),
    ("取消", "Cancel", "取消", "キャンセル"),
    ("关闭", "Close", "關閉", "閉じる"),
    ("知道了", "OK", "知道了", "OK"),
    // Preferences sub-items
    (
        "使用内置默认音效",
        "Use Built-in Sounds",
        "使用內建預設音效",
        "内蔵サウンドを使用",
    ),
    ("全部静音", "Mute All", "全部靜音", "すべてミュート"),
    ("试听", "Test", "試聽", "試聴"),
    ("比较完成", "Compare Complete", "比較完成", "比較完了"),
    ("同步完成", "Sync Complete", "同步完成", "同期完了"),
    ("等待处理", "Attention Needed", "等待處理", "確認待ち"),
    (
        "SMTP 邮件服务器",
        "SMTP Mail Server",
        "SMTP 郵件伺服器",
        "SMTP メールサーバー",
    ),
    ("保存密码", "Save Password", "儲存密碼", "パスワード保存"),
    ("清除密码", "Clear Password", "清除密碼", "パスワード削除"),
    (
        "发送测试邮件",
        "Send Test Email",
        "傳送測試郵件",
        "テストメール送信",
    ),
    (
        "操作确认弹窗",
        "Confirmation Dialogs",
        "操作確認視窗",
        "確認ダイアログ",
    ),
    (
        "恢复全部确认提示",
        "Reset All Confirmations",
        "還原全部確認提示",
        "すべての確認を復元",
    ),
    (
        "已保存的外部应用",
        "Saved External Apps",
        "已儲存的外部應用程式",
        "保存済み外部アプリ",
    ),
    (
        "添加新应用",
        "Add Application",
        "新增應用程式",
        "アプリを追加",
    ),
    (
        "设为双击对比",
        "Set Default Diff",
        "設為雙擊對比",
        "既定の比較ツールに設定",
    ),
    ("取消默认", "Unset Default", "取消預設", "既定を解除"),
    ("双击对比默认", "Default Diff", "雙擊對比預設", "既定の比較"),
    // Remote dialog
    (
        "远程复制目标",
        "Remote Copy Target",
        "遠端複製目標",
        "リモートコピー先",
    ),
    (
        "存档远程连接",
        "Archive Remote Connection",
        "封存遠端連線",
        "アーカイブ用リモート接続",
    ),
    (
        "左侧远程连接",
        "Left Remote Connection",
        "左側遠端連線",
        "左リモート接続",
    ),
    (
        "右侧远程连接",
        "Right Remote Connection",
        "右側遠端連線",
        "右リモート接続",
    ),
    ("设备名称", "Device Name", "裝置名稱", "デバイス名"),
    ("存储位置", "Storage", "儲存位置", "ストレージ"),
    (
        "扫描 USB 设备",
        "Scan USB Devices",
        "掃描 USB 裝置",
        "USB デバイスをスキャン",
    ),
    ("服务器", "Server", "伺服器", "サーバー"),
    ("端口", "Port", "連接埠", "ポート"),
    ("用户名", "Username", "使用者名稱", "ユーザー名"),
    ("密码", "Password", "密碼", "パスワード"),
    (
        "保存到系统凭据库",
        "Save to OS Keychain",
        "儲存至系統憑證庫",
        "OS キーチェーンに保存",
    ),
    (
        "保存到系统凭据库失败：{0}",
        "Failed to save to OS keychain: {0}",
        "儲存至系統憑證庫失敗：{0}",
        "OS キーチェーンへの保存に失敗しました: {0}",
    ),
    ("读取目录", "Browse Folders", "讀取目錄", "フォルダ取得"),
    ("远程目录", "Remote Folder", "遠端目錄", "リモートフォルダ"),
    (
        "清除凭据",
        "Clear Credentials",
        "清除憑證",
        "資格情報を削除",
    ),
    (
        "清除账号授权",
        "Revoke Account",
        "清除帳號授權",
        "アカウント連携を解除",
    ),
    ("继续比较", "Continue Compare", "繼續比較", "比較を続行"),
    (
        "使用此目录",
        "Use Folder",
        "使用此目錄",
        "このフォルダを使用",
    ),
    // Logs & History & Monitor
    ("运行摘要", "Run Summary", "執行摘要", "実行サマリー"),
    (
        "磁盘报告文件",
        "Saved Report Files",
        "磁碟報告檔案",
        "保存済みレポート",
    ),
    ("日志目录", "Log Folder", "日誌目錄", "ログフォルダ"),
    (
        "仅当前任务",
        "Current Task Only",
        "僅目前任務",
        "現在のタスクのみ",
    ),
    ("成功", "Success", "成功", "成功"),
    ("警告", "Warning", "警告", "警告"),
    ("错误", "Error", "錯誤", "エラー"),
    ("清空记录", "Clear Records", "清空紀錄", "履歴をクリア"),
    (
        "导出筛选结果",
        "Export Filtered",
        "匯出篩選結果",
        "絞り込み結果を出力",
    ),
    ("打开", "Open", "開啟", "開く"),
    ("任务版本", "Task Versions", "任務版本", "タスクバージョン"),
    (
        "FreeFileSync 存档",
        "FreeFileSync Archive",
        "FreeFileSync 封存",
        "FreeFileSync アーカイブ",
    ),
    (
        "按时间批次筛选",
        "Filter by Timestamp",
        "依時間批次篩選",
        "タイムスタンプで絞り込み",
    ),
    ("所在目录", "Folder", "所在目錄", "フォルダ"),
    ("恢复", "Restore", "還原", "復元"),
    (
        "启动后自动最小化到系统托盘",
        "Minimize to tray on start",
        "啟動後自動最小化到系統匣",
        "開始時にトレイへ最小化",
    ),
    ("保存设置", "Save Settings", "儲存設定", "設定を保存"),
    ("开始监视", "Start Watch", "開始監視", "監視を開始"),
    (
        "开始自动同步",
        "Start Auto-Sync",
        "開始自動同步",
        "自動同期を開始",
    ),
    (
        "从 .ffs_batch 填充",
        "Load from .ffs_batch",
        "從 .ffs_batch 填入",
        ".ffs_batch から読込",
    ),
    (
        "读取 .ffs_real",
        "Open .ffs_real",
        "讀取 .ffs_real",
        ".ffs_real を開く",
    ),
    (
        "另存为 .ffs_real",
        "Save as .ffs_real",
        "另存為 .ffs_real",
        ".ffs_real に保存",
    ),
    (
        "启动命令监视",
        "Start Command Watch",
        "啟動命令監視",
        "コマンド監視を開始",
    ),
];

static MAP: LazyLock<HashMap<&'static str, (&'static str, &'static str, &'static str)>> =
    LazyLock::new(|| {
        let mut map = HashMap::with_capacity(DICT.len() + desktop::ENTRIES.len());
        for &(zh, en, tw, ja) in DICT.iter().chain(desktop::ENTRIES) {
            map.insert(zh, (en, tw, ja));
        }
        map
    });

/// Translate a static Simplified Chinese UI string into the active language.
/// Zero allocation and zero map lookup when Simplified Chinese is active.
pub fn tr(zh: &'static str) -> &'static str {
    let lang = current();
    if lang == Resolved::ZhCn {
        return zh;
    }
    let Some(&(en, tw, ja)) = MAP.get(zh) else {
        return zh;
    };
    match lang {
        Resolved::ZhCn => zh,
        Resolved::En => en,
        Resolved::ZhTw => tw,
        Resolved::Ja => ja,
    }
}

/// Translate a dynamic string slice if present in the dictionary.
pub fn tr_str(zh: &str) -> Cow<'_, str> {
    let lang = current();
    if lang == Resolved::ZhCn {
        return Cow::Borrowed(zh);
    }
    let Some(&(en, tw, ja)) = MAP.get(zh) else {
        return Cow::Borrowed(zh);
    };
    Cow::Borrowed(match lang {
        Resolved::ZhCn => zh,
        Resolved::En => en,
        Resolved::ZhTw => tw,
        Resolved::Ja => ja,
    })
}

/// Substitute numbered fields once, without treating file names as templates.
pub fn tf(template: &'static str, args: &[&dyn Display]) -> String {
    use std::fmt::Write;
    let mut rest = tr(template);
    let mut out = String::with_capacity(rest.len());
    while let Some((prefix, tail)) = rest.split_once('{') {
        out.push_str(prefix);
        if let Some((field, after)) = tail.split_once('}')
            && let Ok(index) = field.parse::<usize>()
            && let Some(value) = args.get(index)
        {
            write!(out, "{value}").unwrap();
            rest = after;
        } else {
            out.push('{');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_has_complete_non_empty_entries_and_matching_placeholders() {
        let mut seen = std::collections::HashSet::new();
        for &(zh, en, tw, ja) in DICT.iter().chain(desktop::ENTRIES) {
            assert!(!zh.is_empty());
            assert!(seen.insert(zh), "duplicate i18n key: {zh}");
            assert!(!en.is_empty(), "empty English translation for: {zh}");
            assert!(
                !tw.is_empty(),
                "empty Traditional Chinese translation for: {zh}"
            );
            assert!(!ja.is_empty(), "empty Japanese translation for: {zh}");
            for text in [en, tw, ja] {
                assert_eq!(
                    fields(zh),
                    fields(text),
                    "placeholder mismatch: {zh} / {text}"
                );
            }
        }
    }

    fn fields(text: &str) -> Vec<&str> {
        let mut fields: Vec<_> = text
            .split('{')
            .skip(1)
            .filter_map(|part| part.split_once('}').map(|(key, _)| key))
            .collect();
        fields.sort_unstable();
        fields
    }

    #[test]
    fn desktop_translation_calls_have_dictionary_entries() {
        let calls = regex::Regex::new(r#"\b(?:tr|tf|tr_str)\(\s*("(?:[^"\\]|\\.)*")"#).unwrap();
        let mut dirs = vec![
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui"),
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine"),
        ];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let src = std::fs::read_to_string(&path).unwrap();
                    for call in calls.captures_iter(&src) {
                        let key: String = serde_json::from_str(&call[1]).unwrap();
                        if !key.is_ascii() {
                            assert!(MAP.contains_key(key.as_str()), "{}: {key}", path.display());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn format_preserves_braces_in_paths() {
        assert_eq!(tf("{1} {0}", &[&"first", &"dir/{0}"]), "dir/{0} first");
    }

    #[test]
    fn locale_parsing_and_runtime_switching() {
        assert_eq!(parse_locale("zh_CN.UTF-8"), Some(Resolved::ZhCn));
        assert_eq!(parse_locale("zh_TW.UTF-8"), Some(Resolved::ZhTw));
        assert_eq!(parse_locale("zh-Hant-HK"), Some(Resolved::ZhTw));
        assert_eq!(parse_locale("en_US.UTF-8"), Some(Resolved::En));
        assert_eq!(parse_locale("ja_JP.UTF-8"), Some(Resolved::Ja));
        assert_eq!(parse_locale("C"), None);
        assert_eq!(parse_locale("POSIX"), None);

        let prev = current();
        set(Language::En);
        assert_eq!(tr("开始同步"), "Start Sync");
        assert_eq!(cjk_tag(), None);
        set(Language::ZhTw);
        assert_eq!(tr("开始同步"), "開始同步");
        assert_eq!(cjk_tag(), Some("zh-TW"));
        set(Language::Ja);
        assert_eq!(tr("开始同步"), "同期を開始");
        assert_eq!(cjk_tag(), Some("ja-JP"));
        set(match prev {
            Resolved::ZhCn => Language::ZhCn,
            Resolved::En => Language::En,
            Resolved::ZhTw => Language::ZhTw,
            Resolved::Ja => Language::Ja,
        });
    }
}
