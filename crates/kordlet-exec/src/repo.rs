//! The repository a checkout belongs to, as the agent apps group their projects: a job runs in its own worktree, and
//! its session should land in the project the owner already has for that repository, not in a new project per job.
//!
//! The key has Paseo's form (`remote:<host>/<path>`, the path lowercased on GitHub, without `.git`), so the same key
//! finds a Paseo project by its `projectKey` and a Codex project by the checkouts it is rooted at. It is read from the
//! checkout's own `.git` files (a worktree's `gitdir:` file and its `commondir`), never by running git, and carries
//! no credentials: a user name or token in the remote's URL is dropped.

use std::path::{Path, PathBuf};

/// The repository key of the checkout at `dir` (its `origin` remote), if it has one.
pub fn repo_key(dir: &Path) -> Option<String> {
    key_of_url(&origin_url(dir)?)
}

/// The short name of a repository key: its last path segment (`remote:github.com/acme/demo` is `demo`).
pub fn repo_name(key: &str) -> &str {
    key.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(key)
}

/// The URL of the `origin` remote of the checkout at `dir`.
pub fn origin_url(dir: &Path) -> Option<String> {
    let config = std::fs::read_to_string(git_common_dir(dir)?.join("config")).ok()?;
    let mut in_origin = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let section: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            in_origin = section == "[remote\"origin\"]";
            continue;
        }
        if in_origin
            && let Some((name, value)) = line.split_once('=')
            && name.trim().eq_ignore_ascii_case("url")
        {
            let value = value.trim().trim_matches('"').to_string();
            return (!value.is_empty()).then_some(value);
        }
    }
    None
}

/// The directory that holds the repository's shared files (`config`): `.git` itself, or for a worktree the directory
/// its `gitdir:` file names, followed through `commondir`.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let dot = dir.join(".git");
    let git = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot).ok()?;
        let named = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if named.is_absolute() { named } else { dir.join(named) }
    };
    match std::fs::read_to_string(git.join("commondir")) {
        Ok(common) => {
            let common = PathBuf::from(common.trim());
            Some(if common.is_absolute() { common } else { git.join(common) })
        }
        Err(_) => Some(git),
    }
}

/// Paseo's key of a remote URL (`parseGitRemoteLocation` and `deriveProjectKey` in its protocol and server packages):
/// `https://host/owner/repo.git`, `ssh://git@host/owner/repo` and `git@host:owner/repo.git` all become
/// `remote:host/owner/repo`; only https, http, ssh and the scp form with a user name count, a port is kept only when
/// it is not the scheme's default, and the path is lowercased on GitHub. Anything Paseo would not key by remote is
/// `None`, so the two never disagree about which projects belong to a repository.
pub fn key_of_url(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, port, path) = if let Some((scheme, rest)) = url.split_once("://") {
        let default = match scheme.to_ascii_lowercase().as_str() {
            "https" => "443",
            "http" => "80",
            "ssh" => "22",
            _ => return None,
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let authority = authority.rsplit('@').next()?;
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (host, port),
            _ => (authority, ""),
        };
        let port = (!port.is_empty() && port != default).then(|| port.to_string());
        (host.to_string(), port, percent_decoded(path)?)
    } else {
        // scp form: user@host:path (Paseo requires the user name).
        let (user_host, path) = url.split_once(':')?;
        let (user, host) = user_host.split_once('@')?;
        if user.is_empty() || host.contains('@') || host.contains('/') {
            return None;
        }
        (host.to_string(), None, path.to_string())
    };
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let host_ok = host
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        && host.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && host.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
    let path = path.trim().trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if !host_ok || path.is_empty() || path.chars().any(char::is_control) {
        return None;
    }
    let path = if matches!(host.as_str(), "github.com" | "www.github.com") {
        path.to_lowercase()
    } else {
        path.to_string()
    };
    let host = match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    Some(format!("remote:{host}/{path}"))
}

/// `%XX` escapes decoded as `decodeURIComponent` does; a malformed escape is `None`.
fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Whether `dir` is a repository's main checkout (its `.git` is a directory), not a linked worktree such as a
/// Kordlet job's, whose `.git` is a file: only a main checkout stands for the owner's own project.
pub fn is_main_checkout(dir: &Path) -> bool {
    dir.join(".git").is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_remote_form_gives_one_key_and_drops_credentials() {
        let key = Some("remote:github.com/acme/demo".to_string());
        for url in [
            "https://github.com/Acme/Demo.git",
            "https://user:token@github.com/acme/demo",
            "git@github.com:acme/demo.git",
            "ssh://git@github.com/acme/demo.git/",
        ] {
            assert_eq!(key_of_url(url), key, "{url}");
        }
        assert_eq!(
            key_of_url("ssh://git@git.example.org:2222/Team/App.git").as_deref(),
            Some("remote:git.example.org:2222/Team/App")
        );
        // Default ports are dropped and escapes decoded, as Paseo does.
        assert_eq!(key_of_url("ssh://git@github.com:22/acme/demo"), key);
        assert_eq!(key_of_url("https://github.com:443/acme/demo"), key);
        assert_eq!(
            key_of_url("https://git.example.org/team/my%20app").as_deref(),
            Some("remote:git.example.org/team/my app")
        );
        // What Paseo keys by local path, Kordlet does not key at all.
        for url in [
            "/srv/git/demo.git",
            "../demo",
            "file:///srv/demo",
            "",
            "https://github.com/",
            "git://github.com/acme/demo",
            "git+ssh://git@github.com/acme/demo",
            "github.com:acme/demo",
            "https://github.com/acme/%zz",
        ] {
            assert_eq!(key_of_url(url), None, "{url}");
        }
        assert_eq!(repo_name("remote:github.com/acme/demo"), "demo");
    }

    #[test]
    fn a_checkout_and_its_worktree_read_the_same_origin() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(main.join(".git/worktrees/job")).unwrap();
        std::fs::write(
            main.join(".git/config"),
            "[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = https://github.com/other/x\n\
             [remote \"origin\"]\n\turl = git@github.com:Acme/Demo.git\n",
        )
        .unwrap();
        std::fs::write(main.join(".git/worktrees/job/commondir"), "../..\n").unwrap();
        let job = dir.path().join("job");
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(
            job.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/job").display()),
        )
        .unwrap();
        assert_eq!(repo_key(&main).as_deref(), Some("remote:github.com/acme/demo"));
        assert_eq!(repo_key(&job), repo_key(&main));
        assert_eq!(repo_key(dir.path()), None, "no checkout");
        assert!(is_main_checkout(&main) && !is_main_checkout(&job));
    }
}
