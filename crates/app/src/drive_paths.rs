//! File paths changed between Windows drive letters and Linux mount points, so a project (or a
//! backup of one) made on one system finds its files on the other. Folders are paired in
//! Settings > Backups; only paths inside a paired folder change.
use auroracast_core::{DrivePath, Project};

/// `path` as this system writes it (Windows when `windows`), when it's inside a paired folder on the other system.
pub fn translate(path: &str, pairs: &[DrivePath], windows: bool) -> Option<String> {
    for pair in pairs {
        let (win, linux) = (pair.windows.trim().trim_end_matches(['\\', '/']), pair.linux.trim().trim_end_matches('/'));
        if win.is_empty() || linux.is_empty() {
            continue;
        }
        if windows {
            if let Some(rest) = path.strip_prefix(linux) && (rest.is_empty() || rest.starts_with('/')) {
                return Some(format!("{win}{}", rest.replace('/', "\\")));
            }
        } else {
            // Windows doesn't mind letter case or which slash.
            let base = win.replace('/', "\\");
            let path = path.replace('/', "\\");
            if let Some(start) = path.get(..base.len()) && start.eq_ignore_ascii_case(&base) {
                let rest = &path[base.len()..];
                if rest.is_empty() || rest.starts_with('\\') {
                    return Some(format!("{linux}{}", rest.replace('\\', "/")));
                }
            }
        }
    }
    None
}

/// Changes every file path in `project` inside a paired folder to how this system names it,
/// returning how many changed. The pairs themselves are left as they are.
pub fn localize(project: &mut Project, windows: bool) -> anyhow::Result<usize> {
    let pairs = std::mem::take(&mut project.preferences.drive_paths);
    let result = (|| {
        if pairs.is_empty() {
            return Ok(0);
        }
        let mut value = serde_json::to_value(&*project)?;
        let mut changed = 0;
        walk(&mut value, &mut |s| {
            if let Some(local) = translate(s, &pairs, windows) {
                *s = local;
                changed += 1;
            }
        });
        if changed > 0 {
            *project = serde_json::from_value(value)?;
        }
        Ok(changed)
    })();
    project.preferences.drive_paths = pairs;
    result
}

fn walk(value: &mut serde_json::Value, f: &mut impl FnMut(&mut String)) {
    match value {
        serde_json::Value::String(s) => f(s),
        serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, f)),
        serde_json::Value::Object(map) => map.values_mut().for_each(|v| walk(v, f)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stuff() -> Vec<DrivePath> {
        vec![DrivePath { windows: "D:\\".into(), linux: "/run/media/moe/Stuff/".into() }]
    }
    #[test]
    fn paths_follow_the_system() {
        let pairs = stuff();
        assert_eq!(translate("D:\\Alerts\\Follow.mp4", &pairs, false).as_deref(), Some("/run/media/moe/Stuff/Alerts/Follow.mp4"));
        assert_eq!(translate("d:/Alerts/Follow.mp4", &pairs, false).as_deref(), Some("/run/media/moe/Stuff/Alerts/Follow.mp4"));
        assert_eq!(translate("/run/media/moe/Stuff/Alerts/Follow.mp4", &pairs, true).as_deref(), Some("D:\\Alerts\\Follow.mp4"));
        // Already right for this system, another drive, or only a similar name: left alone.
        assert_eq!(translate("/run/media/moe/Stuff/a.png", &pairs, false), None);
        assert_eq!(translate("E:\\a.png", &pairs, false), None);
        assert_eq!(translate("/run/media/moe/Stuffing/a.png", &pairs, true), None);
        assert_eq!(translate("D:a.png", &pairs, false), None);
        assert_eq!(translate("Hello", &pairs, false), None);
    }
    #[test]
    fn a_whole_project_moves_but_keeps_its_pairs() {
        let mut project = Project::default();
        project.preferences.drive_paths = stuff();
        project.sources.push(auroracast_core::Source {
            id: 1,
            name: "Intro".into(),
            kind: auroracast_core::SourceKind::Image { path: "D:\\Pictures\\intro.png".into() },
        });
        assert_eq!(localize(&mut project, false).unwrap(), 1);
        assert!(matches!(&project.sources.last().unwrap().kind, auroracast_core::SourceKind::Image { path } if path == "/run/media/moe/Stuff/Pictures/intro.png"));
        assert_eq!(project.preferences.drive_paths, stuff());
        assert_eq!(localize(&mut project, false).unwrap(), 0, "already this system's");
        assert_eq!(localize(&mut project, true).unwrap(), 1);
        assert!(matches!(&project.sources.last().unwrap().kind, auroracast_core::SourceKind::Image { path } if path == "D:\\Pictures\\intro.png"));
    }
}
