use super::{AppWindow, Item, eq_ic};
use std::collections::HashMap;
use windows::Win32::{
    Foundation::{CloseHandle,FILETIME},
    System::{Diagnostics::ToolHelp::*,Threading::{OpenProcess,GetProcessTimes,PROCESS_QUERY_LIMITED_INFORMATION}},
};

fn path(s: &str) -> &str {
    const PREFIX: &str = "shell:AppsFolder\\";
    if s.get(..PREFIX.len()).is_some_and(|p| eq_ic(p,PREFIX)) { &s[PREFIX.len()..] } else { s }
}

// A launcher can exit before its first window is observed. Only accept one
// unambiguous launcher under the same private install root.
fn launcher(s:&str) -> bool {
    let file = s.rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
    file.ends_with(".exe") && ["launcher","启动器","登录器","启动程序"].iter().any(|w|file.contains(w))
}

fn installed(parent:&str, child:&str) -> bool {
    let Some((dir,_))=parent.rsplit_once('\\') else {return false};
    if !launcher(parent) || !crate::apps::recent_candidate("",parent) {return false}
    let root = match dir.rsplit_once('\\') {
        Some((base,folder)) if eq_ic(folder,"launcher") || eq_ic(folder,"启动器") => base,
        _=>dir,
    };
    if !private(root) || !child.get(..root.len()).is_some_and(|s|eq_ic(s,root))
        || child.as_bytes().get(root.len())!=Some(&b'\\') || eq_ic(parent,child) {return false}
    let relative=&child[root.len()+1..];
    // Don't absorb unrelated sibling programs in a shared directory.
    relative.contains('\\') && crate::apps::recent_candidate("",child)
}

fn bootstrap<'a>(s:&str, paths:impl Iterator<Item=&'a str>)->Option<String>{
    let mut result:Option<&str>=None;
    for candidate in paths.map(path) {
        if eq_ic(candidate,s) {return None}
        if installed(candidate,s) {
            if result.is_some_and(|r|!eq_ic(r,candidate)){return None}
            result=Some(candidate);
        }
    }
    result.map(str::to_owned)
}

fn targets(it:&Item)->impl Iterator<Item=&str> {
    [it.exe.as_deref(),it.launch.as_deref(),it.aumid.as_deref()].into_iter().flatten().map(path)
}

fn pin_path(it: &Item, target: &str) -> bool {
    it.pinned() && it.profile_directory.is_none() && !it.folder &&
        [it.exe.as_deref(),it.launch.as_deref(),it.aumid.as_deref()].into_iter().flatten()
            .any(|s| eq_ic(path(s),target))
}

pub(super) fn covered(pins: &[Item], row: &serde_json::Value) -> bool {
    let exe = row["Exe"].as_str().or_else(||row["Launch"].as_str()).map(path);
    let Some(exe) = exe.filter(|s| s.contains('\\')) else { return false };
    let root = bootstrap(exe,pins.iter().flat_map(targets));
    pins.iter().any(|i| pin_path(i,exe) || root.as_deref().is_some_and(|p|pin_path(i,p)))
}

fn parents() -> HashMap<u32,u32> {
    let mut links = HashMap::new();
    unsafe {
        let Ok(h) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS,0) else {return links};
        let mut p = PROCESSENTRY32W { dwSize:std::mem::size_of::<PROCESSENTRY32W>() as u32,..Default::default() };
        if Process32FirstW(h,&mut p).is_ok() {
            loop {
                links.insert(p.th32ProcessID,p.th32ParentProcessID);
                if Process32NextW(h,&mut p).is_err() {break}
            }
        }
        let _ = CloseHandle(h);
    }
    links
}

fn born(pid:u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,false,pid).ok()?;
        let mut t = [FILETIME::default();4];
        let ok = GetProcessTimes(h,&mut t[0],&mut t[1],&mut t[2],&mut t[3]).is_ok();
        let _ = CloseHandle(h);
        ok.then(|| ((t[0].dwHighDateTime as u64)<<32) | t[0].dwLowDateTime as u64)
    }
}

// Only inherit a parent from a private application directory. Shells,
// shared install roots, browser profiles and separate pinned apps stay distinct.
fn private(dir:&str)->bool {
    let tail = dir.rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
    if !dir.contains('\\') || tail.is_empty() || matches!(tail.as_str(),
        "windows"|"system32"|"syswow64"|"program files"|"program files (x86)"|"windowsapps"|
        "programdata"|"users"|"desktop"|"downloads"|"documents"|"temp"|"local"|"roaming"|
        "steam"|"steamapps"|"epic games"|"library"|"game"|"download"|"applications"|"shared"|"apps"|"games"|"tools"|"bin"|"common"|"programs"|"软件"|"下载"|"桌面") {return false}
    true
}

fn related(parent:&str, child:&str) -> bool {
    let Some((dir,file)) = parent.rsplit_once('\\') else {return false};
    if !private(dir) {return false}
    if matches!(file.to_ascii_lowercase().as_str(),"explorer.exe"|"cmd.exe"|"powershell.exe"|
        "pwsh.exe"|"wt.exe"|"windowsterminal.exe"|"chrome.exe"|"msedge.exe"|"firefox.exe"|
        "brave.exe"|"code.exe"|"steam.exe"|"python.exe"|"node.exe"|"java.exe"|"javaw.exe") {return false}
    child.get(..dir.len()).is_some_and(|s|eq_ic(dir,s)) && child.as_bytes().get(dir.len())==Some(&b'\\')
        && !eq_ic(parent,child) && crate::apps::recent_candidate("",parent)
        && crate::apps::recent_candidate("",child)
}

#[derive(Default)]
pub(super) struct Groups {
    // Cache only while a window of this process exists. No timer or persistent process list.
    cache: HashMap<u32,(String,Option<String>)>,
    launchers: Option<Vec<String>>,
    epoch: usize,
}

impl Groups {
    pub(super) fn resolve(&mut self, wins:&[AppWindow], pins:&[Item]) -> Vec<Option<AppWindow>> {
        let epoch=crate::apps::RECENT_EPOCH.load(std::sync::atomic::Ordering::Relaxed);
        if epoch != self.epoch {
            self.epoch=epoch;
            self.launchers=None;
            self.cache.retain(|_,(_,root)|root.is_some());
        }
        self.cache.retain(|pid,_| wins.iter().any(|w|w.pid==*pid));
        let known=self.launchers.get_or_insert_with(||crate::apps::load_recents().into_iter()
            .filter(|s|launcher(s)).take(14).collect());
        let mut tree = None;
        let mut shell = crate::shell::Shell::default();
        wins.iter().map(|w|{
            let exe = w.exe.as_deref()?;
            if w.profile_directory.is_some() || !exe.contains('\\') {return None}
            if self.cache.get(&w.pid).is_some_and(|(old,_)| !eq_ic(old,exe)) {self.cache.remove(&w.pid);}
            let (_,root) = self.cache.entry(w.pid).or_insert_with(||{
                if pins.iter().any(|i|pin_path(i,exe)) {return (exe.to_owned(),None)}
                let mut root = bootstrap(exe,pins.iter().flat_map(targets))
                    .or_else(||bootstrap(exe,known.iter().map(String::as_str)))
                    .or_else(||bootstrap(exe,wins.iter().filter_map(|w|w.exe.as_deref()).filter(|p|!eq_ic(p,exe))));
                if root.is_none() {
                    let links = tree.get_or_insert_with(parents);
                    let mut pid = w.pid;
                    let mut birth = born(pid);
                    for _ in 0..6 {
                        let Some(&up) = links.get(&pid) else {break};
                        if up==0 || up==pid || up==std::process::id() {break}
                        let Some(time) = born(up) else {break};
                        if !birth.is_some_and(|b|time<=b) {break}
                        let Some(parent) = shell.process_info(up).0 else {break};
                        if !related(&parent,exe) {break}
                        let visible = wins.iter().any(|p|p.pid==up && p.profile_directory.is_none());
                        if visible || pins.iter().any(|i|pin_path(i,&parent)) ||
                            launcher(&parent) {
                            root=Some(parent);
                        }
                        pid=up;birth=Some(time);
                    }
                }
                (exe.to_owned(),root)
            });
            let root = root.as_deref()?;
            if let Some(parent) = wins.iter().find(|p|p.profile_directory.is_none() &&
                p.exe.as_deref().is_some_and(|e|eq_ic(e,root))) {return Some(parent.clone())}
            let mut app=w.clone();
            app.exe=Some(root.into());
            app.aumid=None;app.window_aumid=None;app.relaunch=None;
            Some(app)
        }).collect()
    }
}

pub(super) fn owner(pins:&[Item], app:&AppWindow) -> Option<usize> {
    super::best_pinned_match(pins,app).or_else(||{
        let exe=app.exe.as_deref()?;
        let mut matches=pins.iter().enumerate().filter(|(_,p)|pin_path(p,exe));
        let (i,_) = matches.next()?;
        matches.next().is_none().then_some(i)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_boundaries() {
        assert!(related(r"C:\Apps\Music\Player.exe",r"c:\apps\music\ui\Lyrics.exe"));
        for (a,b) in [(r"C:\Apps\Music\Player.exe",r"C:\Apps\MusicPro\Editor.exe"),
            (r"C:\Windows\explorer.exe",r"C:\Windows\notepad.exe"),
            (r"D:\Downloads\Foo.exe",r"D:\Downloads\Bar.exe"),
            (r"D:\Steam\steam.exe",r"D:\Steam\steamapps\common\Game.exe"),
            (r"D:\Music\Player.exe",r"D:\Music\setup.exe")] {assert!(!related(a,b));}
    }
    #[test]
    fn ambiguous_launchers_and_unrelated_apps_stay_separate() {
        let exe=r"D:\Games\Example\client\main.exe";
        let a=r"D:\Games\Example\launcher.exe";
        let b=r"D:\Games\Example\alt-launcher.exe";
        assert_eq!(bootstrap(exe,[a].into_iter()).as_deref(),Some(a));
        assert!(bootstrap(exe,[a,b].into_iter()).is_none());
        assert!(!installed(r"D:\Games\Launcher.exe",exe));
        assert!(!installed(a,r"D:\Games\Example2\client\main.exe"));
    }
    #[test]
    fn same_app_children_own_one_pin_and_keep_window_handles() {
        let mut pin=Item::new("pin:sample".into(),"sample".into(),None,1.);
        pin.launch=Some(r"shell:AppsFolder\D:\Sample\sample-launcher.exe".into());
        let pins=[pin];
        let wins:Vec<_>=[r"D:\Sample\login\signin.exe",r"D:\Sample\bin\client.exe"].iter().enumerate()
            .map(|(i,exe)|AppWindow{hwnd:Default::default(),pid:101+i as u32,exe:Some((*exe).into()),
                aumid:None,window_aumid:None,profile_directory:None,relaunch:None,title:String::new()}).collect();
        let mut g=Groups{launchers:Some(vec![]),epoch:crate::apps::RECENT_EPOCH.load(std::sync::atomic::Ordering::Relaxed),..Default::default()};
        let roots=g.resolve(&wins,&pins);
        assert_eq!(owner(&pins,roots[0].as_ref().unwrap()),Some(0));
        assert_eq!(owner(&pins,roots[1].as_ref().unwrap()),Some(0));
        assert_ne!(wins[0].pid,wins[1].pid);
        g.resolve(&[],&pins);
        assert!(g.cache.is_empty());
    }
    #[test]
    fn delta_force() {
        for exe in [r"D:\Delta Force\Delta Force\DeltaForceClient.exe",
            r"D:\Delta Force\Delta Force\DeltaForce\Binaries\Win64\DeltaForceClient-Win64-Shipping.exe"] {
            assert_eq!(bootstrap(exe,[r"D:\Delta Force\launcher\delta_force_launcher.exe"].into_iter()).unwrap(),r"D:\Delta Force\launcher\delta_force_launcher.exe");
        }
    }
    #[test]
    fn launcher_and_game() {
        let mut pin=Item::new("pin:game".into(),"game".into(),None,1.);
        pin.launch=Some(r"shell:AppsFolder\D:\ACLOS\aclos-launcher.exe".into());
        for child in [r"D:\ACLOS\Launcher\无畏契约登录器.exe", r"D:\ACLOS\Tencent Games\VALORANT\live\VALORANT.exe",
            r"D:\ACLOS\Tencent Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe"] {
            assert!(covered(std::slice::from_ref(&pin),&serde_json::json!({"Exe":child})));
        }
        assert!(!covered(&[pin],&serde_json::json!({"Exe":r"E:\ACLOS\Launcher\无畏契约登录器.exe"})));
    }
}
