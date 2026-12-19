//! 界面偏好：与模型服务设置分开保存，改了不会重启服务。
//! 文件放在配置文件旁边（qwen4ctl.ui.json），格式是 key=value 行；读不了就用默认值。

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct UiPrefs {
    pub sidebar_collapsed: bool,
    pub composer_h: f32,
}

impl Default for UiPrefs {
    fn default() -> Self {
        UiPrefs { sidebar_collapsed: false, composer_h: 176.0 }
    }
}

impl UiPrefs {
    pub fn path_for(conf: &Path) -> PathBuf {
        conf.with_file_name("qwen4ctl.ui.json")
    }

    /// 读到至少一个已知项才算成功；坏文件返回 None（调用方用默认值，不覆盖它）
    pub fn load(path: &Path) -> Option<UiPrefs> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut p = UiPrefs::default();
        let mut any = false;
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "sidebar_collapsed" => {
                    p.sidebar_collapsed = v.trim() == "1";
                    any = true;
                }
                "composer_h" => {
                    if let Ok(h) = v.trim().parse::<f32>() {
                        if h.is_finite() {
                            p.composer_h = h.clamp(80.0, 340.0);
                            any = true;
                        }
                    }
                }
                _ => {}
            }
        }
        any.then_some(p)
    }

    /// 先写临时文件、读回核对、再改名；不会碰同目录的 qwen4ctl.conf
    pub fn save(&self, path: &Path) -> bool {
        let s = format!(
            "sidebar_collapsed={}\ncomposer_h={:.0}\n",
            if self.sidebar_collapsed { 1 } else { 0 },
            self.composer_h
        );
        let tmp = path.with_extension("ui.json.tmp");
        if std::fs::write(&tmp, s.as_bytes()).is_err() {
            return false;
        }
        if std::fs::read_to_string(&tmp).map(|r| r != s).unwrap_or(true) {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("qwen4ctl-uiprefs-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn p1_05_round_trip_and_clamping() {
        let d = dir("roundtrip");
        let path = UiPrefs::path_for(&d.join("qwen4ctl.conf"));
        assert!(path.ends_with("qwen4ctl.ui.json"));
        let p = UiPrefs { sidebar_collapsed: true, composer_h: 230.0 };
        assert!(p.save(&path));
        assert_eq!(UiPrefs::load(&path), Some(p.clone()));
        assert!(UiPrefs { sidebar_collapsed: false, composer_h: 9000.0 }.save(&path));
        assert_eq!(UiPrefs::load(&path).unwrap().composer_h, 340.0, "越界的输入被夹回允许范围");
    }

    #[test]
    fn p1_05_corrupt_file_means_defaults_and_is_not_rewritten_by_load() {
        let d = dir("corrupt");
        let path = UiPrefs::path_for(&d.join("qwen4ctl.conf"));
        std::fs::write(&path, "\u{99}\u{98}garbage").unwrap();
        assert_eq!(UiPrefs::load(&path), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\u{99}\u{98}garbage", "读失败不改动文件");
        std::fs::write(&path, "theme=dark\n").unwrap();
        assert_eq!(UiPrefs::load(&path), None, "只有未知项的文件不算有效偏好");
    }

    #[test]
    fn p1_05_unknown_keys_are_kept_ignored() {
        let d = dir("unknown");
        let path = UiPrefs::path_for(&d.join("qwen4ctl.conf"));
        std::fs::write(&path, "language=zh\nsidebar_collapsed=1\n").unwrap();
        let p = UiPrefs::load(&path).unwrap();
        assert!(p.sidebar_collapsed);
        assert_eq!(p.composer_h, UiPrefs::default().composer_h);
    }

    #[test]
    fn p1_05_saving_preferences_never_touches_the_service_config() {
        let d = dir("separate");
        let conf = d.join("qwen4ctl.conf");
        std::fs::write(&conf, "port=18080\nmode=exact\n").unwrap();
        let before = std::fs::metadata(&conf).unwrap().modified().unwrap();
        let path = UiPrefs::path_for(&conf);
        assert!(UiPrefs { sidebar_collapsed: true, composer_h: 200.0 }.save(&path));
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), "port=18080\nmode=exact\n");
        assert_eq!(std::fs::metadata(&conf).unwrap().modified().unwrap(), before);
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names, vec!["qwen4ctl.conf".to_string(), "qwen4ctl.ui.json".to_string()], "{names:?}");
    }
}
