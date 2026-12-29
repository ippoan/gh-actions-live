//! `/watch` の絞り込み。1 接続 = 1 [`Watch`]。拡張から来た events / snapshot を受けて、
//! 出すべき行 (前回出した状態から変わったものだけ) を返す。

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// JSON の文字列 / 数値をどちらも文字列で読む (run は文字列で来るが、数値でも同じに扱う)
pub fn field(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn contains_any(status: &str, words: &[&str]) -> bool {
    let s = status.to_lowercase();
    words.iter().any(|w| s.contains(w))
}

/// まだ終わっていない状態 (実測: "queued" / "currently running" / "waiting")
pub fn is_active(status: &str) -> bool {
    contains_any(status, &["running", "queued", "progress", "waiting", "pending", "requested"])
}

pub fn is_bad(status: &str) -> bool {
    contains_any(status, &["fail", "cancel", "timed", "error"])
}

/// run の同一性。run 番号は workflow ごとなので workflow も入れる
pub fn run_key(r: &Value) -> String {
    format!("{}#{}#{}", field(r, "repo"), field(r, "workflow"), field(r, "run"))
}

/// 通知 1 行: `<repo> <workflow> #<run>: <from> → <to> [<ref>] — <title>`
pub fn fmt_line(e: &Value, from: &str, label: &str) -> String {
    let arrow = if from.is_empty() { label.to_string() } else { format!("{from} → {label}") };
    let git_ref = field(e, "ref");
    let tag = if git_ref.is_empty() { String::new() } else { format!(" [{git_ref}]") };
    let title = field(e, "title");
    let title = if title.is_empty() { String::new() } else { format!(" — {}", title.chars().take(80).collect::<String>()) };
    format!("{} {} #{}: {arrow}{tag}{title}", field(e, "repo"), field(e, "workflow"), field(e, "run"))
}

/// 条件に関係なく全 /watch へ流す run: retest workflow (`Release Wave Retest`) の失敗。
/// backend の更新で front 側 repo の retest が走るので、backend を見ているセッションにも届ける
pub fn is_broadcast(e: &Value, status: &str) -> bool {
    field(e, "workflow").to_lowercase().contains("retest") && is_bad(status)
}

/// PR の配信のタグを切る workflow の失敗。この run には PR 番号が付かない (`workflow_run` で走り、題も固定) ので、
/// `pr` の見張りには repo だけ見て届ける。落ちるとタグも配信の run も現れず、黙って止まる
fn is_tag_release_failure(e: &Value, status: &str) -> bool {
    field(e, "workflow").to_lowercase().contains("tag release") && is_bad(status)
}

/// 配信のタグ (`v0.0.1088`) か。branch 名と取り違えないよう、`v` の後は数字と `.` だけ
fn is_release_tag(git_ref: &str) -> bool {
    git_ref.strip_prefix('v').is_some_and(|v| v.contains('.') && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// 同じ key を重ねると OR、違う key は AND。`pr` と `ref` の間だけは OR
/// (branch の run は PR 番号が後から付くことがあり、マージ後の main とタグの run は branch が違う)
#[derive(Debug, Default)]
pub struct Filter {
    repo: Vec<String>,
    git_ref: Vec<String>,
    pr: Vec<String>,
    run: Vec<String>,
    workflow: Vec<String>,
    by: Vec<String>,
    all: bool,
    /// 途中経過を出さない。失敗はすぐ、成功は見えている run が全部終わったときに 1 行にまとめる
    quiet: bool,
}

impl Filter {
    pub fn parse(pairs: &[(String, String)]) -> Result<Self, String> {
        let mut f = Self::default();
        for (k, v) in pairs {
            let list = match k.as_str() {
                "repo" => &mut f.repo,
                "ref" => &mut f.git_ref,
                "pr" => &mut f.pr,
                "run" => &mut f.run,
                "workflow" => &mut f.workflow,
                "by" => &mut f.by,
                "all" => {
                    f.all = true;
                    continue;
                }
                "quiet" => {
                    f.quiet = true;
                    continue;
                }
                _ => return Err(format!("知らない条件: {k} (repo / ref / pr / run / workflow / by / all / quiet)")),
            };
            if !v.is_empty() {
                list.push(v.clone());
            }
        }
        let none = [&f.repo, &f.git_ref, &f.pr, &f.run, &f.workflow, &f.by].iter().all(|l| l.is_empty());
        if none && !f.all {
            // 全量が流れるとセッションの通知が埋まる。明示したときだけ許す
            return Err("条件が無い。repo / ref / pr / run / workflow / by のどれかを付ける (全部見るなら all=1)".into());
        }
        Ok(f)
    }

    pub fn matches(&self, r: &Value) -> bool {
        let exact = |list: &[String], v: String| list.is_empty() || list.contains(&v);
        let git_ref = field(r, "ref");
        let workflow = field(r, "workflow").to_lowercase();
        // 拡張が ref を 40 文字で切るので、こちらも先頭 40 文字で比べる
        let ref_hit = self.git_ref.iter().any(|x| x.chars().take(40).collect::<String>() == git_ref);
        let pr_hit = self.pr.contains(&field(r, "pr"));
        exact(&self.repo, field(r, "repo"))
            && ((self.git_ref.is_empty() && self.pr.is_empty()) || ref_hit || pr_hit)
            && exact(&self.run, field(r, "run"))
            && (self.workflow.is_empty() || self.workflow.iter().any(|x| workflow.contains(&x.to_lowercase())))
            && exact(&self.by, field(r, "by"))
    }
}

pub struct Watch {
    filter: Filter,
    /// run_key -> (run 番号, 最後に出した状態)
    seen: HashMap<String, (String, String)>,
    /// 条件外で流した retest 失敗 (run_key + 状態)。`seen` に混ぜると `done()` の判定が狂う
    broadcast: HashSet<String>,
    /// `pr` の見張りが見た配信のタグ。flip (Release Wave) の run は PR 番号も ref も持たず、題にタグだけが入るので、これで拾う
    tags: HashSet<String>,
    /// quiet のとき、まだ知らせていない成功 (`<workflow> #<run>`)
    finished: Vec<String>,
}

impl Watch {
    pub fn new(filter: Filter) -> Self {
        Self { filter, seen: HashMap::new(), broadcast: HashSet::new(), tags: HashSet::new(), finished: Vec::new() }
    }

    fn matches(&mut self, r: &Value) -> bool {
        if self.filter.matches(r) {
            let git_ref = field(r, "ref");
            if self.filter.pr.contains(&field(r, "pr")) && is_release_tag(&git_ref) {
                self.tags.insert(git_ref);
            }
            return true;
        }
        // 別の repo にも同じ番号のタグがあるので、repo を絞った見張りだけ
        self.filter.repo.contains(&field(r, "repo"))
            && field(r, "workflow").to_lowercase().contains("release wave")
            && field(r, "title").split_whitespace().any(|word| self.tags.contains(word))
    }

    pub fn on_message(&mut self, msg: &Value) -> Vec<String> {
        let mut out = Vec::new();
        match msg["type"].as_str() {
            Some("events") => {
                for e in msg["events"].as_array().into_iter().flatten() {
                    let label = field(e, "label");
                    if self.matches(e) {
                        self.emit(e, &field(e, "from"), &label, &mut out);
                    } else if is_broadcast(e, &label) && self.broadcast.insert(format!("{}#{label}", run_key(e))) {
                        out.push(format!("retest 失敗 (全 watch へ): {}", fmt_line(e, &field(e, "from"), &label)));
                    } else if !self.filter.pr.is_empty()
                        && self.filter.repo.contains(&field(e, "repo"))
                        && is_tag_release_failure(e, &label)
                        && self.broadcast.insert(format!("{}#{label}", run_key(e)))
                    {
                        out.push(format!("タグが切れていない (この PR のものとは限らない): {}", fmt_line(e, &field(e, "from"), &label)));
                    }
                }
            }
            Some("snapshot") => {
                // 終わった過去の run は出さない。run 指定か、前に出した run (切断中に終わった) だけは出す
                for r in msg["runs"].as_array().into_iter().flatten() {
                    let status = field(r, "status");
                    if self.matches(r)
                        && (is_active(&status) || !self.filter.run.is_empty() || self.seen.contains_key(&run_key(r)))
                    {
                        self.emit(r, "", &status, &mut out);
                    }
                }
            }
            _ => {}
        }
        if !self.finished.is_empty() && self.seen.values().all(|(_, s)| !is_active(s)) {
            out.push(format!("実行中の run は無い。成功: {}", std::mem::take(&mut self.finished).join(", ")));
        }
        out
    }

    // 前回出した状態と違うときだけ出す (拡張が繋ぎ直して同じ snapshot が来ても二重に出さない)
    fn emit(&mut self, e: &Value, from: &str, status: &str, out: &mut Vec<String>) {
        let key = run_key(e);
        let prev = self.seen.get(&key).map(|(_, s)| s.clone());
        if prev.as_deref() == Some(status) {
            return;
        }
        let from = prev.unwrap_or_else(|| from.to_string());
        self.seen.insert(key, (field(e, "run"), status.to_string()));
        if !self.filter.quiet || is_bad(status) {
            out.push(fmt_line(e, &from, status));
        } else if !is_active(status) {
            // ref も出す: PR の CI・マージ後の main・タグ (配信) のどれが終わったかを見分ける
            let git_ref = field(e, "ref");
            // ref の無い flip は題 (`release-wave-flip v0.0.1088`) を出す
            let title = field(e, "title");
            let tag = match (git_ref.is_empty(), title.is_empty()) {
                (false, _) => format!(" [{git_ref}]"),
                (true, false) => format!(" ({})", title.chars().take(80).collect::<String>()),
                (true, true) => String::new(),
            };
            self.finished.push(format!("{} {} #{}{tag}", field(e, "repo"), field(e, "workflow"), field(e, "run")));
        }
    }

    /// run 指定の番号が全部見えていて、見えたものが全部終わっている
    pub fn done(&self) -> bool {
        !self.filter.run.is_empty()
            && self.filter.run.iter().all(|n| {
                let mut hits = self.seen.values().filter(|(run, _)| run == n).peekable();
                hits.peek().is_some() && hits.all(|(_, s)| !is_active(s))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn watch(q: &[(&str, &str)]) -> Watch {
        let pairs: Vec<_> = q.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Watch::new(Filter::parse(&pairs).unwrap())
    }

    fn snap() -> Value {
        json!({ "type": "snapshot", "runs": [
            { "repo": "ippoan/x", "workflow": "CI", "run": "10", "status": "currently running", "ref": "feat-a", "title": "t" },
            { "repo": "ippoan/y", "workflow": "CI", "run": "5", "status": "currently running", "ref": "feat-b", "title": "u" },
            { "repo": "ippoan/x", "workflow": "CI", "run": "9", "status": "completed successfully", "ref": "feat-a", "title": "s" },
        ] })
    }

    #[test]
    fn run_shows_current_state_ignores_other_repos_and_finishes() {
        let mut w = watch(&[("repo", "ippoan/x"), ("workflow", "ci"), ("run", "10")]);
        assert_eq!(w.on_message(&snap()), ["ippoan/x CI #10: currently running [feat-a] — t"]);
        assert!(!w.done());
        let ev = json!({ "type": "events", "events": [
            { "repo": "ippoan/y", "workflow": "CI", "run": "5", "from": "currently running", "label": "failed", "ref": "feat-b" },
            { "repo": "ippoan/x", "workflow": "CI", "run": "10", "from": "currently running", "label": "completed successfully", "ref": "feat-a", "title": "t" },
        ] });
        assert_eq!(w.on_message(&ev), ["ippoan/x CI #10: currently running → completed successfully [feat-a] — t"]);
        assert!(w.done());
    }

    #[test]
    fn already_finished_run_is_done_immediately() {
        let mut w = watch(&[("repo", "ippoan/x"), ("run", "9")]);
        assert_eq!(w.on_message(&snap()), ["ippoan/x CI #9: completed successfully [feat-a] — s"]);
        assert!(w.done());
    }

    #[test]
    fn ref_only_shows_active_runs_from_snapshot_and_never_finishes() {
        let mut w = watch(&[("ref", "feat-a")]);
        assert_eq!(w.on_message(&snap()), ["ippoan/x CI #10: currently running [feat-a] — t"]);
        assert!(!w.done());
    }

    #[test]
    fn repeated_snapshot_is_quiet_but_runs_finished_while_away_are_shown() {
        let mut w = watch(&[("ref", "feat-a")]);
        w.on_message(&snap());
        assert!(w.on_message(&snap()).is_empty());
        let mut s = snap();
        s["runs"][0]["status"] = "failed".into();
        assert_eq!(w.on_message(&s), ["ippoan/x CI #10: currently running → failed [feat-a] — t"]);
    }

    #[test]
    fn ref_is_compared_by_first_40_chars() {
        let long = "a".repeat(50);
        let mut w = watch(&[("ref", &long)]);
        let ev = json!({ "type": "events", "events": [
            { "repo": "o/r", "workflow": "CI", "run": "1", "label": "queued", "ref": "a".repeat(40) },
        ] });
        assert_eq!(w.on_message(&ev).len(), 1);
    }

    #[test]
    fn retest_failure_reaches_unrelated_watch_once_without_finishing_it() {
        let mut w = watch(&[("repo", "ippoan/rust-alc-api"), ("run", "77")]);
        let ev = json!({ "type": "events", "events": [
            { "repo": "ippoan/alc-app", "workflow": "Release Wave Retest", "run": "77", "from": "currently running", "label": "failed", "title": "release-wave-retest" },
            { "repo": "ippoan/alc-app", "workflow": "Release Wave Retest", "run": "78", "from": "currently running", "label": "completed successfully" },
            { "repo": "ippoan/alc-app", "workflow": "CI", "run": "79", "from": "currently running", "label": "failed" },
        ] });
        assert_eq!(
            w.on_message(&ev),
            ["retest 失敗 (全 watch へ): ippoan/alc-app Release Wave Retest #77: currently running → failed — release-wave-retest"]
        );
        // 拡張が同じ events を 2 度送っても 1 回だけ
        assert!(w.on_message(&ev).is_empty());
        // 同じ run 番号でも別 repo の retest で run 指定の watch を終わらせない
        assert!(!w.done());
    }

    #[test]
    fn quiet_shows_failures_at_once_and_successes_in_one_line_when_nothing_runs() {
        let ev = |run: &str, label: &str| json!({ "type": "events", "events": [
            { "repo": "o/r", "workflow": "CI", "run": run, "label": label, "ref": "b" },
        ] });
        let mut w = watch(&[("ref", "b"), ("quiet", "1")]);
        for (run, label) in [("1", "queued"), ("2", "queued"), ("3", "currently running"), ("1", "currently running")] {
            assert!(w.on_message(&ev(run, label)).is_empty());
        }
        assert!(w.on_message(&ev("1", "completed successfully")).is_empty());
        assert_eq!(w.on_message(&ev("2", "failed")), ["o/r CI #2: queued → failed [b]"]);
        assert_eq!(w.on_message(&ev("3", "completed successfully")), ["実行中の run は無い。成功: o/r CI #1 [b], o/r CI #3 [b]"]);
        // 同じ知らせが重なっても、後から別の run が動いても、前の成功を出し直さない
        assert!(w.on_message(&ev("3", "completed successfully")).is_empty());
        assert!(w.on_message(&ev("4", "queued")).is_empty());
        assert_eq!(w.on_message(&ev("4", "completed successfully")), ["実行中の run は無い。成功: o/r CI #4 [b]"]);
    }

    #[test]
    fn pr_follows_branch_then_main_then_tag_and_reports_a_failed_tag_release() {
        let ev = |workflow: &str, run: &str, label: &str, git_ref: &str, pr: &str| json!({ "type": "events", "events": [
            { "repo": "o/r", "workflow": workflow, "run": run, "label": label, "ref": git_ref, "pr": pr },
        ] });
        let ok = "completed successfully";
        let mut w = watch(&[("repo", "o/r"), ("ref", "feat"), ("pr", "7"), ("quiet", "1")]);
        // branch の run は PR 番号がまだ無くても ref で拾う
        assert!(w.on_message(&ev("CI", "1", "queued", "feat", "")).is_empty());
        assert_eq!(w.on_message(&ev("CI", "1", ok, "feat", "7")), ["実行中の run は無い。成功: o/r CI #1 [feat]"]);
        // マージ後の main と、タグの配信は PR 番号で拾う
        assert!(w.on_message(&ev("CI", "2", "queued", "main", "7")).is_empty());
        assert!(w.on_message(&ev("CI", "3", "queued", "v0.0.9", "7")).is_empty());
        assert!(w.on_message(&ev("CI", "2", ok, "main", "7")).is_empty());
        assert_eq!(w.on_message(&ev("CI", "3", ok, "v0.0.9", "7")), ["実行中の run は無い。成功: o/r CI #2 [main], o/r CI #3 [v0.0.9]"]);
        // 別の PR・番号の無い run は拾わない
        assert!(w.on_message(&ev("CI", "4", "failed", "main", "8")).is_empty());
        assert!(w.on_message(&ev("CI", "5", "failed", "main", "")).is_empty());
        // タグを切る workflow は番号が付かないので、失敗だけ 1 回届ける
        assert!(w.on_message(&ev("Tag Release", "6", ok, "main", "")).is_empty());
        let failed = ev("Tag Release", "7", "failed", "main", "");
        assert_eq!(w.on_message(&failed), ["タグが切れていない (この PR のものとは限らない): o/r Tag Release #7: failed [main]"]);
        assert!(w.on_message(&failed).is_empty());
        // pr の無い見張りには届けない
        assert!(watch(&[("repo", "o/r"), ("ref", "feat")]).on_message(&failed).is_empty());
    }

    #[test]
    fn pr_watch_remembers_its_tag_and_follows_the_flip() {
        let ev = |workflow: &str, run: &str, label: &str, git_ref: &str, pr: &str, title: &str| json!({ "type": "events", "events": [
            { "repo": "o/r", "workflow": workflow, "run": run, "label": label, "ref": git_ref, "pr": pr, "title": title },
        ] });
        let ok = "completed successfully";
        let mut w = watch(&[("repo", "o/r"), ("ref", "feat"), ("pr", "7"), ("quiet", "1")]);
        // タグを見る前の flip は拾わない
        assert!(w.on_message(&ev("Release Wave", "1", "failed", "", "", "flip v0.0.9")).is_empty());
        assert_eq!(w.on_message(&ev("CI", "2", ok, "v0.0.9", "7", "t (#7)")), ["実行中の run は無い。成功: o/r CI #2 [v0.0.9]"]);
        assert!(w.on_message(&ev("Release Wave", "3", "queued", "", "", "flip v0.0.9")).is_empty());
        assert_eq!(w.on_message(&ev("Release Wave", "3", ok, "", "", "flip v0.0.9")), ["実行中の run は無い。成功: o/r Release Wave #3 (flip v0.0.9)"]);
        assert_eq!(w.on_message(&ev("Release Wave", "4", "failed", "", "", "flip v0.0.9")), ["o/r Release Wave #4: failed — flip v0.0.9"]);
        // 別のタグの flip (前方一致を含む) と、題にタグの無い run は拾わない
        assert!(w.on_message(&ev("Release Wave", "5", "failed", "", "", "flip v0.0.90")).is_empty());
        assert!(w.on_message(&ev("Release Wave", "6", "failed", "", "", "release-wave-flip")).is_empty());
        assert!(!is_release_tag("main") && !is_release_tag("v2") && !is_release_tag("v1.x"));
    }

    #[test]
    fn rejects_missing_or_unknown_conditions() {
        assert!(Filter::parse(&[]).is_err());
        assert!(Filter::parse(&[("repo".into(), String::new())]).is_err());
        assert!(Filter::parse(&[("branch".into(), "x".into())]).is_err());
        assert!(Filter::parse(&[("quiet".into(), "1".into())]).is_err());
        assert!(Filter::parse(&[("all".into(), "1".into())]).is_ok());
    }
}
