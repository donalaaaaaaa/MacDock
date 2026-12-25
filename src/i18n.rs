//! Interface language: English (the source strings), Indonesian or Simplified Chinese. Strings stay English in the code and go
//! through `t` where they are shown; anything missing from the table shows in English.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    Id,
    ZhCn,
}


static LANG: AtomicU8 = AtomicU8::new(0);

/// Config value ("auto", "en", "id", "zh-CN") → the language to show. Auto follows the Windows display language.
pub fn resolve(setting: &str) -> Lang {
    match setting {
        "zh-CN" => Lang::ZhCn,
        "id" => Lang::Id,
        "en" => Lang::En,
        _ => from_windows_ui_language(unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() }),
    }
}

fn from_windows_ui_language(id: u16) -> Lang {
    match id {
        // Windows simplified Chinese IDs: zh-Hans, zh-CN, zh-SG and neutral zh.
        0x0004 | 0x0804 | 0x1004 | 0x7804 => Lang::ZhCn,
        id if id & 0x03ff == 0x21 => Lang::Id,
        _ => Lang::En,
    }
}

pub fn set(setting: &str) {
    LANG.store(resolve(setting) as u8, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        n if n == Lang::ZhCn as u8 => Lang::ZhCn,
        n if n == Lang::Id as u8 => Lang::Id,
        _ => Lang::En,
    }
}

/// `s` in the interface language.
pub fn t(s: &str) -> &str {

    match lang() {
        Lang::En => s,
        Lang::Id => id(s).unwrap_or(s),
        Lang::ZhCn => zh(s).unwrap_or(s),
    }
}

// Keep both format strings checked by Rust, including numeric precision and named arguments.
macro_rules! localized_format {
    ($english:literal, $chinese:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::lang() == $crate::i18n::Lang::ZhCn {
            format!($chinese $(, $arg)*)
        } else {
            format!($english $(, $arg)*)
        }
    };
}

pub(crate) use localized_format as fmt;

/// A template with one `{}` (e.g. "Hide {}"), translated, then filled in.
pub fn fill(template: &str, v: &str) -> String {
    t(template).replacen("{}", v, 1)
}

fn id(s: &str) -> Option<&'static str> {
    Some(match s {
        "Efficiency" => "Efisiensi",
        "Balanced" => "Seimbang",
        "Performance" => "Performa",
        "Power Mode" => "Mode Daya",
        "Output" => "Output",
        "Loading…" => "Memuat…",
        "No output devices" => "Tidak ada perangkat output",
        "Built-in Display" => "Layar Bawaan",
        "Looking for displays…" => "Mencari layar…",
        "This display's brightness can't be changed from Windows (DDC/CI is off or unsupported)." => "Kecerahan layar ini tidak bisa diatur dari Windows (DDC/CI mati atau tidak didukung).",
        "Dark Mode" => "Mode Gelap",
        "Display Settings…" => "Pengaturan Layar…",
        "Sound Settings…" => "Pengaturan Suara…",
        "Power Settings…" => "Pengaturan Daya…",
        "Bluetooth Settings…" => "Pengaturan Bluetooth…",
        "No Bluetooth adapter found." => "Adaptor Bluetooth tidak ditemukan.",
        "Bluetooth is off." => "Bluetooth mati.",
        "My Devices" => "Perangkat Saya",
        "Looking for devices…" => "Mencari perangkat…",
        "No paired devices" => "Belum ada perangkat yang dipasangkan",
        "Not Connected" => "Tidak Terhubung",
        "Energy Saver is on, so Windows runs at Efficiency until it turns off." => "Penghemat Energi menyala, jadi Windows tetap di mode Efisiensi sampai dimatikan.",
        "Speakers" => "Speaker",
        "Hide {}" => "Sembunyikan {}",
        "Quit {}" => "Keluar dari {}",
        "Quit Dock" => "Keluar dari Dock",
        "New Window" => "Jendela Baru",
        "Open" => "Buka",
        "Close Current Window…" => "Tutup Jendela Saat Ini…",
        "Close the window “{}”?" => "Tutup jendela “{}”?",
        "Windows could not deliver the close request. Quit from the app instead." => "Windows tidak dapat mengirim permintaan untuk menutup jendela. Keluar melalui aplikasi.",
        "Copy" => "Salin",
        "Turn Hiding On" => "Nyalakan Sembunyi Otomatis",
        "Turn Hiding Off" => "Matikan Sembunyi Otomatis",
        "Show Recent Apps" => "Tampilkan App Terbaru",
        "Show Downloads Stack" => "Tampilkan Tumpukan Unduhan",
        "Dock Settings…" => "Pengaturan Dock…",
        "Keep in Dock" => "Simpan di Dock",
        "Remove from Dock" => "Hapus dari Dock",
        "Remove from Recents" => "Hapus dari Terbaru",
        "Change Icon…" => "Ubah Ikon…",
        "Open in Explorer" => "Buka di Explorer",
        "Show in Explorer" => "Tampilkan di Explorer",
        "Open Downloads" => "Buka Unduhan",
        "No files" => "Tidak ada file",
        "Empty Recycle Bin" => "Kosongkan Recycle Bin",
        "Apps" => "Apps",
        "Spotlight Search" => "Cari dengan Spotlight",
        "Application" => "Aplikasi",
        "Search the Web for" => "Cari di web",
        "System Settings" => "Pengaturan Sistem",
        "Calculator" => "Kalkulator",
        "Document" => "Dokumen",
        "Bluetooth & devices" => "Bluetooth & perangkat",
        "Network & internet" => "Jaringan & internet",
        "Mobile hotspot" => "Hotspot seluler",
        "Airplane mode" => "Mode pesawat",
        "Display" => "Layar",
        "Night light" => "Cahaya malam",
        "Graphics" => "Grafis",
        "Sound" => "Suara",
        "Volume mixer" => "Mixer volume",
        "Notifications" => "Notifikasi",
        "Power & battery" => "Daya & baterai",
        "Storage" => "Penyimpanan",
        "Multitasking" => "Multitugas",
        "Remote Desktop" => "Desktop Jarak Jauh",
        "Activation" => "Aktivasi",
        "Recovery" => "Pemulihan",
        "Troubleshoot" => "Pemecahan masalah",
        "About" => "Tentang",
        "Personalization" => "Personalisasi",
        "Background" => "Latar belakang",
        "Colors" => "Warna",
        "Themes" => "Tema",
        "Lock screen" => "Layar kunci",
        "Taskbar" => "Bilah tugas",
        "Fonts" => "Font",
        "Installed apps" => "Aplikasi terinstal",
        "Default apps" => "Aplikasi default",
        "Startup apps" => "Aplikasi startup",
        "Optional features" => "Fitur opsional",
        "Your info" => "Info Anda",
        "Sign-in options" => "Opsi masuk",
        "Date & time" => "Tanggal & waktu",
        "Language & region" => "Bahasa & wilayah",
        "Printers & scanners" => "Printer & pemindai",
        "Game Mode" => "Mode Game",
        "Accessibility" => "Aksesibilitas",
        "Text size" => "Ukuran teks",
        "Privacy & security" => "Privasi & keamanan",
        "Camera" => "Kamera",
        "Microphone" => "Mikrofon",
        "Location" => "Lokasi",
        "Utilities" => "Utilitas",
        "Productivity & Finance" => "Produktivitas & Keuangan",
        "Entertainment" => "Hiburan",
        "Information & Reading" => "Informasi & Bacaan",
        "Social" => "Sosial",
        "Creativity" => "Kreativitas",
        "Developer Tools" => "Alat Developer",
        "Games" => "Game",
        "Other" => "Lainnya",
        "Dock Settings" => "Pengaturan Dock",
        "Dock" => "Dock",
        "Size" => "Ukuran",
        "Magnification" => "Pembesaran",
        "Left" => "Kiri",
        "Bottom" => "Bawah",
        "Right" => "Kanan",
        "Off" => "Mati",
        "Show recent apps" => "Tampilkan app terbaru",
        "Show Downloads stack" => "Tampilkan tumpukan Unduhan",
        "Menu Bar" => "Bilah Menu",
        "Desktop" => "Desktop",
        "Reduce motion" => "Kurangi gerakan",
        "Language" => "Bahasa",
        "Auto" => "Otomatis",
        "Glass tint" => "Warna kaca",
        "None" => "Tidak ada",
        "Dark" => "Gelap",
        "Light" => "Terang",
        "Colour" => "Warna",
        "General" => "Umum",
        "Show an app's windows on hover" => "Tampilkan jendela app saat hover",
        "Windows on hover" => "Jendela saat hover",
        "Previews" => "Pratinjau",
        "Fan" => "Kipas",
        "A dot for each window" => "Satu titik untuk tiap jendela",
        "Alt+Space opens Spotlight" => "Alt+Spasi membuka Spotlight",
        "Alt+` switches between an app's windows" => "Alt+` berpindah antar jendela app",
        "Click cycles through an app's windows" => "Klik berpindah antar jendela app",
        "Show dock over full-screen apps" => "Tampilkan dock di atas app layar penuh",
        "Menu bar over full-screen apps" => "Menu bar tetap tampil di atas app layar penuh",
        "Show All Windows" => "Tampilkan Semua Jendela",
        "Minimize All" => "Minimalkan Semua",
        "Close All Windows" => "Tutup Semua Jendela",
        "Close all {n} windows of {app}?" => "Tutup semua {n} jendela {app}?",
        "Connected" => "Terhubung",
        "On" => "Nyala",
        "Takeover" => "Ambil Alih",
        "Fully transparent dock" => "Dock transparan penuh",
        "Transparent Dock" => "Dock Transparan",
        "Rust Windows Takeover" => "Pengambilalihan Windows (Rust)",
        "Take over Win / Win+S / Win+A / Win+N" => "Ambil alih Win / Win+S / Win+A / Win+N",
        "Reclaim Windows Shell RAM" => "Bebaskan RAM Shell Windows",
        "Native Rust Clipboard History (Win+V)" => "Riwayat Papan Klip Rust (Win+V)",
        "Native Rust Volume HUD OSD" => "HUD Volume Rust Bawaan",
        "Reclaim Windows Memory Now" => "Bebaskan Memori Windows Sekarang",
        "Reclaim Windows Memory" => "Bebaskan Memori Windows",
        "Open Activity & Memory Monitor" => "Buka Monitor Aktivitas & Memori",
        "Activity & Memory Monitor…" => "Monitor Aktivitas & Memori…",
        "Activity & Memory Monitor" => "Monitor Aktivitas & Memori",
        "Clipboard History…" => "Riwayat Papan Klip…",
        "Clipboard History" => "Riwayat Papan Klip",
        "Clear" => "Hapus",
        "Type to filter clips… (Enter to paste)" => "Ketik untuk menyaring… (Enter tempel)",
        "Clipboard is empty. Copy text anywhere to record it." => "Papan klip kosong. Salin teks di mana saja untuk merekam.",
        "No matching clipboard items" => "Tidak ada item yang cocok",
        "Just now" => "Baru saja",
        "CPU" => "CPU",
        "System Memory" => "Memori Sistem",
        "MacDock Footprint" => "Memori MacDock",
        "Reclaimed from Win Shell" => "RAM Dibebaskan",
        "Reclaim & Trim RAM" => "Bebaskan & Pangkas RAM",
        "Open Task Manager" => "Buka Task Manager",
        "Windows Shell Takeover" => "Status Pengambilalihan Shell",
        "Top Memory Processes" => "Proses Memori Tertinggi",
        "Trim" => "Pangkas",
        "End" => "Akhiri",
        "Reclaimed" => "Dibebaskan",
        "Ended" => "Diakhiri",
        "Trimmed" => "Dipangkas",
        "0 MB" => "0 MB",
        "Start Menu → Apps" => "Menu Mulai → Aplikasi",
        "Windows Search → Spotlight" => "Pencarian → Spotlight",
        "Widgets Bloat" => "Widget WebView2",
        "Quick Settings / OSD" => "Pengaturan Cepat / OSD",
        "Takeover Active" => "Aktif",
        "Partial Takeover" => "Sebagian",
        "Takeover Off" => "Mati",
        "Known Networks" => "Jaringan Dikenal",
        "Other Networks" => "Jaringan Lainnya",
        "Saved" => "Tersimpan",
        "Wi-Fi Settings…" => "Pengaturan Wi-Fi…",
        "Wi-Fi is off." => "Wi-Fi mati.",
        "No Wi-Fi adapter found." => "Adaptor Wi-Fi tidak ditemukan.",
        "Looking for networks…" => "Mencari jaringan…",
        "No networks found" => "Tidak ada jaringan ditemukan",
        "Encrypted" => "Terenkripsi",
        "Open network" => "Terbuka",
        "Loading apps…" => "Memuat aplikasi…",
        _ => return None,
    })
}

fn zh(s: &str) -> Option<&'static str> {
    Some(match s {
        "Output" => "输出",
        "No output devices" => "没有输出设备",
        "Built-in Display" => "内置显示器",
        "Looking for displays…" => "正在查找显示器…",
        "This display's brightness can't be changed from Windows (DDC/CI is off or unsupported)." => "无法从 Windows 调整此显示器的亮度（DDC/CI 已关闭或不受支持）。",
        "Display Settings…" => "显示设置…",
        "Sound Settings…" => "声音设置…",
        "Power Settings…" => "电源设置…",
        "Bluetooth Settings…" => "蓝牙设置…",
        "No Bluetooth adapter found." => "未找到蓝牙适配器。",
        "Bluetooth is off." => "蓝牙已关闭。",
        "My Devices" => "我的设备",
        "Looking for devices…" => "正在查找设备…",
        "No paired devices" => "没有已配对的设备",
        "Not Connected" => "未连接",
        "Energy Saver is on, so Windows runs at Efficiency until it turns off." => "节能模式已开启，Windows 将保持最佳能效，直到其关闭。",
        "Speakers" => "扬声器",
        "Hide {}" => "隐藏 {}",
        "Quit {}" => "退出 {}",
        "Quit Dock" => "退出程序坞…",
        "New Window" => "新建窗口",
        "Open" => "打开",
        "Close Current Window…" => "关闭当前窗口…",
        "Close the window “{}”?" => "关闭窗口“{}”？",
        "Windows could not deliver the close request. Quit from the app instead." => "Windows 未能投递关闭请求。请切换到应用内退出。",
        "Close Current Tab" => "关闭当前标签页",
        "Recent Items" => "最近项目",
        "Quit {}…" => "退出 {}…",
        "Quit Dock and restore the Windows taskbar?" => "退出程序坞并恢复 Windows 任务栏？",
        "Copy" => "复制",
        "Turn Hiding On" => "开启自动隐藏",
        "Turn Hiding Off" => "关闭自动隐藏",
        "Show Recent Apps" => "显示最近使用的应用",
        "Show Downloads Stack" => "显示下载文件堆栈",
        "Dock Settings…" => "程序坞设置…",
        "Keep in Dock" => "保留在程序坞中",
        "Remove from Dock" => "从程序坞移除",
        "Remove from Recents" => "从最近使用中移除",
        "Change Icon…" => "更改图标…",
        "Open in Explorer" => "在文件资源管理器中打开",
        "Show in Explorer" => "在文件资源管理器中显示",
        "Open Downloads" => "打开下载文件夹",
        "No files" => "没有文件",
        "Empty Recycle Bin" => "清空回收站",
        "Apps" => "应用",
        "Spotlight Search" => "聚焦搜索",
        "Application" => "应用程序",
        "Search the Web for" => "在网上搜索",
        "Utilities" => "工具",
        "AI Assistants" => "AI 助手",
        "Browsers" => "浏览器",
        "Devices" => "设备",
        "System Tools" => "系统",
        "Files & Storage" => "文件",
        "Network Tools" => "网络",
        "Productivity & Finance" => "办公",
        "Entertainment" => "娱乐",
        "Information & Reading" => "阅读",
        "Social" => "社交",
        "Creativity" => "创意",
        "Developer Tools" => "开发",
        "Games" => "游戏",
        "Other" => "其他",
        "Dock Settings" => "程序坞设置",
        "Dock" => "程序坞",
        "Size" => "大小",
        "Magnification" => "图标放大",
        "Left" => "左侧",
        "Bottom" => "底部",
        "Right" => "右侧",
        "Off" => "关闭",
        "Show recent apps" => "显示最近使用的应用",
        "Show Downloads stack" => "显示下载文件堆栈",
        "Menu Bar" => "菜单栏",
        "Desktop" => "桌面",
        "Reduce motion" => "减弱动态效果",
        "Language" => "语言",
        "Auto" => "自动",
        "Glass tint" => "玻璃着色",
        "None" => "无",
        "Light" => "浅色",
        "General" => "通用",
        "Show an app's windows on hover" => "悬停时显示应用的窗口",
        "Windows on hover" => "悬停时的窗口样式",
        "Previews" => "预览",
        "Fan" => "扇形",
        "A dot for each window" => "每个窗口一个圆点",
        "Alt+Space opens Spotlight" => "Alt+Space 打开聚焦搜索",
        "Alt+` switches between an app's windows" => "Alt+` 在应用的各个窗口间切换",
        "Click cycles through an app's windows" => "点击在应用的各个窗口间切换",
        "Show dock over full-screen apps" => "在全屏应用上显示程序坞",
        "Menu bar over full-screen apps" => "在全屏应用上显示菜单栏",
        "Show All Windows" => "显示所有窗口",
        "Minimize All" => "全部最小化",
        "Close All Windows" => "关闭所有窗口",
        "Close all {n} windows of {app}?" => "要关闭 {app} 的全部 {n} 个窗口吗？",
        "On" => "开启",
        "Bluetooth" => "蓝牙",
        "Unavailable" => "不可用",
        "Dark Mode" => "深色模式",
        "Power Mode" => "电源模式",
        "Efficiency" => "最佳能效",
        "Balanced" => "平衡",
        "Performance" => "最佳性能",
        "Saver" => "节能",
        "Display" => "显示",
        "Sound" => "声音",
        "Not connected · Ethernet" => "未连接 · 使用以太网",
        "Not connected" => "未连接",
        "Checking Wi-Fi…" => "正在检测 Wi-Fi…",
        "Windows could not change Wi-Fi state" => "Windows 未能切换 Wi-Fi 状态",
        "Connected" => "已连接",
        "Notifications" => "通知",
        "Background apps" => "后台应用",
        "The notification area could not be hosted." => "无法加载通知区域。",
        "Loading…" => "正在加载…",
        "Nothing running in the background." => "没有正在运行的后台应用。",
        "Timeout" => "连接超时",
        "Windows could not start shutdown." => "Windows 未能启动关机流程。",
        "Windows could not start the restart." => "Windows 未能启动重启流程。",
        "Restart now?" => "现在重新启动电脑吗？",
        "Shut down now?" => "现在关闭电脑吗？",
        "File Explorer" => "文件资源管理器",
        "System" => "系统",
        "Recycle Bin" => "回收站",
        "Downloads" => "下载",
        "Icons and images" => "图标和图片",
        "All files" => "所有文件",
        "Choose an icon" => "选择图标",
        "Mouse" => "鼠标",
        "Keyboard" => "键盘",
        "Touchpad" => "触摸板",
        "System Settings" => "系统设置",
        "Calculator" => "计算器",
        "Document" => "文档",
        "Folder" => "文件夹",
        "Bluetooth & devices" => "蓝牙和设备",
        "Network & internet" => "网络和 Internet",
        "Mobile hotspot" => "移动热点",
        "Airplane mode" => "飞行模式",
        "Proxy" => "代理",
        "Night light" => "夜间模式",
        "Graphics" => "图形",
        "Volume mixer" => "音量合成器",
        "Power & battery" => "电源和电池",
        "Storage" => "存储",
        "Multitasking" => "多任务处理",
        "Clipboard" => "剪贴板",
        "Remote Desktop" => "远程桌面",
        "Activation" => "激活",
        "Recovery" => "恢复",
        "Troubleshoot" => "疑难解答",
        "About" => "系统信息",
        "Personalization" => "个性化",
        "Background" => "背景",
        "Colors" => "颜色",
        "Themes" => "主题",
        "Lock screen" => "锁屏界面",
        "Taskbar" => "任务栏",
        "Fonts" => "字体",
        "Installed apps" => "已安装的应用",
        "Default apps" => "默认应用",
        "Startup apps" => "启动应用",
        "Optional features" => "可选功能",
        "Your info" => "账户信息",
        "Sign-in options" => "登录选项",
        "Date & time" => "日期和时间",
        "Language & region" => "语言和区域",
        "Printers & scanners" => "打印机和扫描仪",
        "Game Mode" => "游戏模式",
        "Accessibility" => "辅助功能",
        "Text size" => "文本大小",
        "Privacy & security" => "隐私和安全性",
        "Camera" => "摄像头",
        "Microphone" => "麦克风",
        "Location" => "位置",
        "Windows Update" => "Windows 更新",
        "Colour" => "颜色",
        "Dark" => "深色",
        "Calendar" => "日历",
        "May" => "5月",
        "Takeover" => "接管与内存",
        "Motion" => "动效",
        "Fully transparent dock" => "隐藏程序坞玻璃底板（纯图标浮动）",
        "Transparent Dock" => "隐藏程序坞玻璃底板",
        "Layout & Glass" => "布局与外观",
        "Items & Behavior" => "项目与交互",
        "macOS icon tiles" => "应用图标方框底板",
        "Icon size" => "图标大小",
        "Edge gap" => "边缘间距",
        "Position" => "屏幕位置",
        "Automatically hide and show" => "自动隐藏和显示",
        "Live glass backdrop" => "实时液态玻璃背景",
        "Window hover previews" => "悬停显示窗口预览",
        "Unread badges" => "未读消息角标",
        "One dot per window" => "每个窗口一个圆点",
        "Click cycles windows" => "点击切换应用窗口",
        "Show on all displays" => "在所有显示器上显示",
        "Reveal over full-screen apps" => "在全屏应用上呼出程序坞",
        "GPU Genie & Springs" => "GPU 神奇效果与弹簧动效",
        "GPU Genie minimize effect" => "GPU 神奇最小化效果",
        "Genie duration (ms)" => "神奇效果时长 (ms)",
        "Magnification spring speed" => "放大弹簧速度",
        "Auto-hide spring speed" => "自动隐藏弹簧速度",
        "Auto-hide delay (ms)" => "自动隐藏延迟 (ms)",
        "Bounce icons on launch" => "启动应用时图标弹跳",
        "Keep bouncing for attention" => "需要关注时持续弹跳",
        "Reset motion defaults" => "重置动效默认值",
        "Show menu bar (restart)" => "显示顶部菜单栏（需重启）",
        "Solid bar over maximized windows" => "窗口最大化时菜单栏不透明",
        "Keep bar over full-screen apps" => "在全屏应用上保持显示",
        "Customize Menu Items" => "自定义顶部菜单项",
        "Show \"File\" menu" => "显示“文件”菜单",
        "Show \"Edit\" menu" => "显示“编辑”菜单",
        "Show \"View\" menu" => "显示“视图”菜单",
        "Show \"Go\" menu" => "显示“前往”菜单",
        "Show \"Terminal\" menu" => "显示“终端”菜单",
        "Show \"History\" menu" => "显示“历史记录”菜单",
        "Show \"Bookmarks\" menu" => "显示“书签”菜单",
        "Show \"Tabs\" menu" => "显示“标签页”菜单",
        "Show \"Window\" menu" => "显示“窗口”菜单",
        "Show \"Help\" menu" => "显示“帮助”菜单",
        "Customize menu items…" => "自定义顶部菜单…",
        "Hide app menus (File, Edit, View…)" => "隐藏顶部应用菜单（文件、编辑、视图…）",
        "Hide app menus" => "隐藏顶部应用菜单",
        "Restore hidden menu items" => "恢复全部顶部菜单项",
        "Show all menus" => "恢复全部菜单",
        "Show system tray chevron" => "显示系统托盘按钮",
        "Show battery percentage" => "显示电池百分比",
        "System & Shortcuts" => "系统与快捷键",
        "Hide Windows taskbar" => "隐藏 Windows 任务栏",
        "macOS Alt+Tab switcher (restart)" => "macOS 风格 Alt+Tab 切换器（需重启）",
        "Alt+` cycles app windows" => "Alt+` 切换同应用窗口",
        "Reset all settings" => "重置全部设置",
        "Restart MacDock to apply changes" => "重启 MacDock 以应用更改",
        "File" => "文件",
        "Edit" => "编辑",
        "View" => "视图",
        "Window" => "窗口",
        "Help" => "帮助",
        "About This PC" => "关于本机",
        "System Settings…" => "系统设置…",
        "Microsoft Store…" => "微软商店…",
        "Force Quit…" => "强制退出…",
        "Sleep" => "睡眠",
        "Restart…" => "重新启动…",
        "Shut Down…" => "关机…",
        "Lock Screen" => "锁定屏幕",
        "Show Battery Percentage" => "显示电池百分比",
        "Background apps button" => "显示后台应用按钮",
        "Automatically Hide Dock" => "自动隐藏程序坞",
        "Open Dock at Login" => "登录时自动启动",
        "Hide Others" => "隐藏其他",
        "New Tab" => "新建标签页",
        "Open…" => "打开…",
        "Save" => "保存",
        "Save As…" => "存储为…",
        "Print…" => "打印…",
        "Close Window" => "关闭窗口",
        "Undo" => "撤销",
        "Redo" => "重做",
        "Cut" => "剪切",
        "Paste" => "粘贴",
        "Select All" => "全选",
        "Find…" => "查找…",
        "Emoji & Symbols" => "表情与符号",
        "Enter Full Screen" => "进入全屏",
        "Zoom In" => "放大",
        "Zoom Out" => "缩小",
        "Actual Size" => "实际大小",
        "Minimize" => "最小化",
        "Zoom" => "缩放",
        "Move to Left Half" => "移到屏幕左侧",
        "Move to Right Half" => "移到屏幕右侧",
        "Show Desktop" => "显示桌面",
        "New Desktop" => "新建桌面",
        "Previous Desktop" => "上一个桌面",
        "Next Desktop" => "下一个桌面",
        "{} Help" => "{} 帮助",
        "Windows Tips" => "Windows 使用提示",
        "Back" => "返回",
        "Remove from Recently Opened" => "从最近打开中移除",
        "Automatic Category" => "自动分类",
        "Applications" => "应用程序",
        "Rust Windows Takeover" => "Rust 接管 Windows 功能与内存回收",
        "Take over Win / Win+S / Win+A / Win+N" => "接管 Win / Win+S / Win+A / Win+N 快捷键",
        "Reclaim Windows Shell RAM" => "回收 Windows 壳层内存（开始菜单/搜索/小组件）",
        "Native Rust Clipboard History (Win+V)" => "原生 Rust 剪贴板历史（Win+V 接管）",
        "Native Rust Volume HUD OSD" => "原生 Rust 音量悬浮提示（OSD）",
        "Reclaim Windows Memory Now" => "立即回收 Windows 壳层内存",
        "Reclaim Windows Memory" => "立即回收 Windows 内存",
        "Open Activity & Memory Monitor" => "打开活动与内存监视器",
        "Activity & Memory Monitor…" => "活动与内存监视器…",
        "Activity & Memory Monitor" => "活动与内存监视器",
        "Clipboard History…" => "剪贴板历史…",
        "Clipboard History" => "剪贴板历史",
        "Clear" => "清空",
        "Type to filter clips… (Enter to paste)" => "输入关键词筛选…（回车直接粘贴）",
        "Clipboard is empty. Copy text anywhere to record it." => "剪贴板为空，在任意位置复制文本即可记录。",
        "No matching clipboard items" => "未找到匹配的剪贴板记录",
        "Just now" => "刚刚",
        "CPU" => "处理器",
        "System Memory" => "系统内存",
        "MacDock Footprint" => "MacDock 内存占用",
        "Reclaimed from Win Shell" => "已回收 Win 壳层内存",
        "Reclaim & Trim RAM" => "立即回收并整理内存",
        "Open Task Manager" => "打开任务管理器",
        "Windows Shell Takeover" => "Windows 壳层接管状态",
        "Top Memory Processes" => "高内存进程",
        "Trim" => "整理",
        "End" => "结束",
        "Reclaimed" => "已回收",
        "Ended" => "已结束",
        "Trimmed" => "已整理",
        "0 MB" => "0 MB（已接管）",
        "Start Menu → Apps" => "开始菜单 → 应用抽屉",
        "Start Menu → MacDock Apps" => "开始菜单 → 应用抽屉",
        "Windows Search → Spotlight" => "系统搜索 → 聚焦搜索",
        "Widgets Bloat" => "小组件 WebView2",
        "Widgets Board (WebView2)" => "小组件面板 (WebView2)",
        "Widgets Service" => "小组件后台服务",
        "Quick Settings / OSD" => "快速设置 / 音量提示",
        "Quick Settings / Volume OSD" => "快速设置 / 音量提示",
        "Takeover Active" => "全面接管中",
        "Partial Takeover" => "部分接管",
        "Takeover Off" => "已关闭",
        "Previous Track" => "上一首",
        "Play" => "播放",
        "Pause" => "暂停",
        "Next Track" => "下一首",
        "Screenshot" => "截图",
        "Lock this PC now?" => "现在锁定电脑吗？",
        "Clear All" => "清除全部",
        "No notifications" => "暂无通知",
        "Cancel" => "取消",
        "OK" => "好",
        "Lock" => "锁定",
        "Quit" => "退出",
        "Close" => "关闭",
        "Shut Down" => "关机",
        "Restart" => "重新启动",
        "Permanently erase all items in the Recycle Bin?" => "确定要永久清空回收站中的所有项目吗？此操作无法撤销。",
        "Screenshot copied to clipboard" => "截图已复制到剪贴板",
        "Drag to select · Enter full screen · Esc cancel" => "拖拽选择区域 · Enter 全屏 · Esc 取消",
        "Windows could not enter sleep." => "Windows 未能进入睡眠。",
        "Snipping Overlay → Native Rust Snip" => "系统截图层 → 原生 Rust 截图",
        "Known Networks" => "已知网络",
        "Other Networks" => "其他网络",
        "Saved" => "已保存",
        "Wi-Fi Settings…" => "Wi-Fi 设置…",
        "Wi-Fi is off." => "Wi-Fi 已关闭。",
        "No Wi-Fi adapter found." => "未找到 Wi-Fi 适配器。",
        "Looking for networks…" => "正在查找网络…",
        "No networks found" => "未找到网络",
        "Encrypted" => "已加密",
        "Open network" => "开放",
        "Loading apps…" => "正在加载应用…",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_distinguishes_chinese_scripts() {
        for id in [0x0804, 0x1004, 0x0004, 0x7804] {
            assert_eq!(from_windows_ui_language(id), Lang::ZhCn);
        }
        for id in [0x0404, 0x0c04, 0x1404, 0x7c04, 0x0409] {
            assert_eq!(from_windows_ui_language(id), Lang::En);
        }
        assert_eq!(from_windows_ui_language(0x0421), Lang::Id);
        assert_eq!(resolve("zh-CN"), Lang::ZhCn);
    }

    #[test]
    fn window_and_fullscreen_strings_are_translated() {
        for s in [
            "Show an app's windows on hover", "Windows on hover", "Previews", "Fan", "A dot for each window",
            "Click cycles through an app's windows", "Show dock over full-screen apps", "Menu bar over full-screen apps",
            "Alt+Space opens Spotlight", "Alt+` switches between an app's windows",
            "Show All Windows", "Minimize All", "Close All Windows", "Close all {n} windows of {app}?",
        ] {
            assert!(id(s).is_some(), "no Indonesian for {s:?}");
            assert!(zh(s).is_some(), "no Simplified Chinese for {s:?}");
        }
    }

    #[test]
    fn menubar_and_settings_are_translated_in_chinese() {
        for s in [
            "File", "Edit", "View", "Window", "Help",
            "About This PC", "System Settings…", "Microsoft Store…", "Force Quit…",
            "Sleep", "Restart…", "Shut Down…", "Lock Screen",
            "Show Battery Percentage", "Background apps button",
            "Automatically Hide Dock", "Open Dock at Login",
            "Motion", "Icon size", "Edge gap", "Position",
            "Live glass backdrop", "Reset all settings",
        ] {
            assert!(zh(s).is_some(), "no Simplified Chinese for {s:?}");
        }
    }

    #[test]
    fn falls_back_to_english() {
        set("id");
        assert_eq!(t("Copy"), "Salin");
        assert_eq!(t("Something new"), "Something new");
        assert_eq!(fill("Hide {}", "Chrome"), "Sembunyikan Chrome");
        set("zh-CN");
        assert_eq!(t("Copy"), "复制");
        assert_eq!(t("Close Current Window…"),"关闭当前窗口…");
        assert_eq!(fill("Close the window “{}”?","A"),"关闭窗口“A”？");
        assert_eq!(fill("Quit {}", "Chrome"), "退出 Chrome");
        set("en");
        assert_eq!(t("Copy"), "Copy");
        assert_eq!(t("Close Current Window…"),"Close Current Window…");
        assert_eq!(fill("Close the window “{}”?","A"),"Close the window “A”?");
        assert_eq!(fill("Quit {}", "Chrome"), "Quit Chrome");
    }

    #[test]
    fn wifi_subpanel_strings_are_translated() {
        for s in [
            "Known Networks",
            "Other Networks",
            "Saved",
            "Wi-Fi Settings…",
            "Wi-Fi is off.",
            "No Wi-Fi adapter found.",
            "Looking for networks…",
            "No networks found",
            "Encrypted",
            "Open network",
            "Connected",
            "Loading apps…",
        ] {
            assert!(id(s).is_some(), "no Indonesian for {s:?}");
            assert!(zh(s).is_some(), "no Simplified Chinese for {s:?}");
        }
        assert_eq!(zh("Loading apps…"), Some("正在加载应用…"));
        assert_eq!(id("Loading apps…"), Some("Memuat aplikasi…"));
        assert_eq!(zh("Known Networks"), Some("已知网络"));
        assert_eq!(zh("Other Networks"), Some("其他网络"));
        assert_eq!(zh("Wi-Fi Settings…"), Some("Wi-Fi 设置…"));
        assert_eq!(zh("Encrypted"), Some("已加密"));
        assert_eq!(zh("Open network"), Some("开放"));
        assert_eq!(zh("Open"), Some("打开"));
    }
}

/// The time as Windows is set to show it (Region > short time): 12- or 24-hour, a leading zero or not, and the
/// AM/PM marker before or after (#21: the clock was always 24-hour). Read each time, so a change applies at once.
pub fn hm(hour: u16, minute: u16) -> String {
    fn locale(kind: u32) -> String {
        let mut buf = [0u16; 80];
        let n = unsafe { windows::Win32::Globalization::GetLocaleInfoEx(windows::core::PCWSTR::null(), kind, Some(&mut buf)) };
        String::from_utf16_lossy(&buf[..(n.max(1) as usize - 1).min(buf.len())])
    }
    const LOCALE_SSHORTTIME: u32 = 0x79;
    const LOCALE_S1159: u32 = 0x28;
    const LOCALE_S2359: u32 = 0x29;
    format_hm(&locale(LOCALE_SSHORTTIME), hour, minute, || locale(if hour < 12 { LOCALE_S1159 } else { LOCALE_S2359 }))
}

/// `hm` for a given short-time pattern ("h:mm tt", "HH:mm", "tt h:mm"...); `mark` gives the AM/PM text.
fn format_hm(pattern: &str, hour: u16, minute: u16, mark: impl FnOnce() -> String) -> String {
    let twelve = pattern.contains('h') && !pattern.contains('H');
    let pad = pattern.contains(if twelve { "hh" } else { "HH" }) || pattern.is_empty();
    let h = if twelve { (hour + 11) % 12 + 1 } else { hour };
    let t = if pad { format!("{h:02}:{minute:02}") } else { format!("{h}:{minute:02}") };
    if !twelve {
        return t;
    }
    let mark = mark();
    let mark = mark.trim();
    if mark.is_empty() {
        t
    } else if pattern.find('t').is_some_and(|i| pattern.find('h').is_some_and(|j| i < j)) {
        format!("{mark}{t}") // zh-CN and others put it first, with no space ("下午3:05")
    } else {
        format!("{t} {mark}")
    }
}

#[cfg(test)]
mod hm_tests {
    use super::format_hm;
    #[test]
    fn follows_the_windows_time_pattern() {
        assert_eq!(format_hm("HH:mm", 9, 5, || "AM".into()), "09:05");
        assert_eq!(format_hm("H:mm", 9, 5, || "AM".into()), "9:05");
        assert_eq!(format_hm("h:mm tt", 0, 7, || "AM".into()), "12:07 AM");
        assert_eq!(format_hm("h:mm tt", 23, 42, || "PM".into()), "11:42 PM");
        assert_eq!(format_hm("hh:mm tt", 13, 0, || "PM".into()), "01:00 PM");
        assert_eq!(format_hm("tt h:mm", 15, 5, || "下午".into()), "下午3:05");
        assert_eq!(format_hm("h:mm", 12, 30, || String::new()), "12:30");
        assert_eq!(format_hm("", 8, 1, || "AM".into()), "08:01");
    }
}
