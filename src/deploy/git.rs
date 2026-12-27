//! Where apps come from: links to git repositories.

use percent_encoding::percent_decode_str;
use reqwest::Url;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

/// What to deploy, as understood from what the user typed or pasted.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// https:// link that git can fetch
    pub repo: String,
    /// Branch, tag or commit; None is the repository's default branch
    pub branch: Option<String>,
    /// Folder of the app inside the repository, if not the top
    pub subdir: Option<String>,
}

impl Source {
    /// Accepts clone links and the address of a folder on GitHub or GitLab, as
    /// copied from the browser. An explicit branch or folder wins over the link's.
    pub fn parse(link: &str, branch: Option<&str>, subdir: Option<&str>) -> Result<Self, String> {
        let link = link.trim();
        if link.is_empty() {
            return Err("a link to a git repository is required".into());
        }
        let not_a_link = || {
            format!("'{link}' is not a link to a git repository; it should look like https://github.com/you/app")
        };
        let url = match link.split_once("://") {
            Some(("https", _)) => Url::parse(link),
            Some(_) => return Err(format!("{} (only https:// links work)", not_a_link())),
            // "github.com/you/app"; but not "./app", "app" or "git@github.com:you/app"
            None => match link.split_once('/') {
                Some((host, _)) if host.trim_matches('.').contains('.') && !host.contains(['@', ':']) => {
                    Url::parse(&format!("https://{link}"))
                }
                _ => return Err(not_a_link()),
            },
        };
        let mut url = url.map_err(|_| not_a_link())?;
        if !url.username().is_empty() || url.password().is_some() {
            // It would end up in the database, the logs and on the dashboard.
            return Err("remove the user name or token from the link; it would be visible to others".into());
        }
        url.set_query(None);
        url.set_fragment(None);

        let path = url.path().trim_matches('/').to_string();
        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let tree = match url.host_str() {
            Some("github.com") => (parts.get(2) == Some(&"tree")).then_some(2),
            _ => parts.windows(2).position(|w| w == ["-", "tree"]).map(|at| at + 1),
        };
        let in_link: Vec<String> = match tree {
            Some(at) => parts.drain(at..).skip(1).map(|p| percent_decode_str(p).decode_utf8_lossy().into()).collect(),
            None => Vec::new(),
        };
        if parts.last() == Some(&"-") {
            parts.pop();
        }
        if parts.is_empty() {
            return Err(not_a_link());
        }
        url.set_path(&parts.join("/"));

        let given = |value: Option<&str>| value.map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let branch = given(branch);
        // Only the branch's name tells where it ends: "tree/fix/login/web" may be the branch "fix/login".
        let rest = in_link.join("/");
        let (link_branch, link_subdir) = match &branch {
            Some(b) if rest == *b => (None, ""),
            Some(b) if rest.starts_with(&format!("{b}/")) => (None, &rest[b.len() + 1..]),
            _ => match rest.split_once('/') {
                Some((b, dir)) => (Some(b), dir),
                None => (Some(rest.as_str()), ""),
            },
        };
        let branch = branch.or_else(|| given(link_branch));
        if let Some(b) = branch.as_deref().filter(|b| !valid_ref(b)) {
            return Err(format!("'{b}' is not a valid branch, tag or commit"));
        }
        let subdir = given(subdir).or_else(|| given(Some(link_subdir)));
        let subdir = subdir.map(|dir| clean_subdir(&dir)).transpose()?.filter(|dir| !dir.is_empty());
        Ok(Self { repo: url.to_string(), branch, subdir })
    }

    /// A name for the app: its folder's, or else the repository's.
    pub fn app_name(&self) -> String {
        let path = self.subdir.as_deref().unwrap_or(&self.repo);
        let last = path.rsplit('/').next().unwrap_or("");
        let last = percent_decode_str(last.strip_suffix(".git").unwrap_or(last)).decode_utf8_lossy();
        let name: String = last.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect();
        name.trim_matches('-').chars().take(64).collect()
    }
}

/// Nothing that git would read as an option, a refspec or a pattern.
fn valid_ref(name: &str) -> bool {
    name.len() <= 255
        && !name.starts_with(['-', '+', '/'])
        && !name.contains("..")
        && !name.contains(|c: char| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
}

fn clean_subdir(dir: &str) -> Result<String, String> {
    let parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.iter().any(|p| *p == ".." || *p == ".git" || p.contains('\0')) {
        return Err(format!("'{dir}' is not a folder inside the repository"));
    }
    Ok(parts.join("/"))
}

/// A git command that never asks questions and only talks https.
pub fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=60"]) // give up on a stalled download
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    // The server may itself have been started by git, e.g. from a hook.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        cmd.env_remove(name);
    }
    // Submodules and redirects bring links of their own. Whoever runs the server may allow more.
    if std::env::var_os("GIT_ALLOW_PROTOCOL").is_none() {
        cmd.env("GIT_ALLOW_PROTOCOL", "https");
    }
    cmd
}

/// Id and first line of the commit checked out in `dir`.
pub async fn head(dir: &Path) -> Option<(String, String)> {
    let out = command(dir, &["log", "-1", "--format=%H%n%s"]).output().await.ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (sha, subject) = text.trim_end().split_once('\n').unwrap_or((text.trim_end(), ""));
    (out.status.success() && !sha.is_empty()).then(|| (sha.to_string(), subject.chars().take(200).collect()))
}

#[cfg(test)]
mod tests {
    use super::Source;

    fn parse(link: &str) -> (String, Option<String>, Option<String>) {
        let s = Source::parse(link, None, None).unwrap();
        (s.repo, s.branch, s.subdir)
    }

    #[test]
    fn understands_links_people_paste() {
        let repo = "https://github.com/you/shop".to_string();
        let some = |s: &str| Some(s.to_string());
        for link in [
            "https://github.com/you/shop",
            " https://github.com/you/shop/ ",
            "github.com/you/shop",
            "https://github.com/you/shop?tab=readme-ov-file#install",
        ] {
            assert_eq!(parse(link), (repo.clone(), None, None), "{link}");
        }
        assert_eq!(parse("https://github.com/you/shop.git").0, "https://github.com/you/shop.git");
        assert_eq!(parse("https://github.com/you/shop/tree/dev"), (repo.clone(), some("dev"), None));
        assert_eq!(parse("https://github.com/you/shop/tree/main/My%20Apps/web/"), (repo, some("main"), some("My Apps/web")));
        assert_eq!(
            parse("https://gitlab.com/group/sub/shop/-/tree/main/api"),
            ("https://gitlab.com/group/sub/shop".into(), some("main"), some("api"))
        );
    }

    #[test]
    fn explicit_choices_win_over_the_link() {
        let link = "https://github.com/you/shop/tree/fix/login/web";
        let parse = |branch, subdir| Source::parse(link, branch, subdir).unwrap();
        let s = parse(Some("fix/login"), None);
        assert_eq!((s.branch.as_deref(), s.subdir.as_deref()), (Some("fix/login"), Some("web")));
        let s = parse(Some(" "), Some("/api/./v2/"));
        assert_eq!((s.branch.as_deref(), s.subdir.as_deref()), (Some("fix"), Some("api/v2")));
    }

    #[test]
    fn refuses_everything_else() {
        for link in [
            "", "shop", "./shop", "../shop", "/srv/shop", "~/shop", "C:\\shop", "file:///srv/shop", "http://github.com/you/shop",
            "ssh://git@github.com/you/shop", "git@github.com:you/shop.git", "ext::sh -c id", "--upload-pack=id",
            "https://github.com", "https://", "https://token@github.com/you/shop", "https://me:pw@github.com/you/shop",
        ] {
            assert!(Source::parse(link, None, None).is_err(), "{link}");
        }
        let repo = "https://github.com/you/shop";
        for branch in ["--upload-pack=id", "+main", "a:b", "a b", "a..b", "refs/*"] {
            assert!(Source::parse(repo, Some(branch), None).is_err(), "{branch}");
        }
        for subdir in ["..", "a/../../b", ".git"] {
            assert!(Source::parse(repo, None, Some(subdir)).is_err(), "{subdir}");
        }
    }

    #[test]
    fn names_the_app() {
        let name = |link: &str| Source::parse(link, None, None).unwrap().app_name();
        assert_eq!(name("https://github.com/you/shop.git"), "shop");
        assert_eq!(name("https://github.com/you/my.site"), "my-site");
        assert_eq!(name("https://github.com/you/shop/tree/main/apps/My%20App"), "My-App");
    }
}
