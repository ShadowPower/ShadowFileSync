//! Render a self-contained report. Paths, names and errors are text only.
use super::*;
use serde_json::Value;

const HTML: &str = r#"<!doctype html>
<html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<title>ShadowFileSync　运行日志</title>
<style>
:root{color-scheme:light dark;--page:#f3f6fb;--bg:#fff;--fg:#17253e;--muted:#51617d;--line:#dce4ef;--brand:#2859c6;--err:#b53642}
@media(prefers-color-scheme:dark){:root{--page:#101826;--bg:#192333;--fg:#f1f5fc;--muted:#b7c2d5;--line:#34455d;--brand:#90b7ff;--err:#ff9e99}}
body{background:var(--page);color:var(--fg);font:14px/1.65 system-ui,sans-serif;margin:0;padding:4vw}
main{max-width:860px;margin:auto;background:var(--bg);border:1px solid var(--line);border-radius:14px;padding:clamp(16px,4vw,40px);overflow-wrap:anywhere}
header{font-size:13px;letter-spacing:.05em;font-weight:650;color:var(--brand)}
h1{margin:.3em 0;font-size:24px}h2{margin:1.2em 0 .4em;font-size:16px;border-top:1px solid var(--line);padding-top:16px}
p{margin:.4em 0;color:var(--muted);white-space:pre-wrap;font-variant-numeric:tabular-nums}
strong{display:block;color:var(--err);white-space:pre-wrap}
</style><main><header>ShadowFileSync　运行日志</header>"#;

struct Page<'a> {
    out: &'a mut dyn Write,
    html: bool,
}
impl<'a> Page<'a> {
    fn start(out: &'a mut dyn Write, format: LogFormat) -> Result<Self> {
        let html = format == LogFormat::Html;
        writeln!(
            out,
            "{}",
            if html {
                HTML
            } else {
                "ShadowFileSync　运行日志"
            }
        )?;
        Ok(Self { out, html })
    }
    fn line(&mut self, tag: &str, text: &str) -> Result<()> {
        if self.html {
            write!(self.out, "<{tag}>")?;
            let mut last = 0;
            for (idx, b) in text.bytes().enumerate() {
                let esc = match b {
                    b'&' => "&amp;",
                    b'<' => "&lt;",
                    b'>' => "&gt;",
                    b'"' => "&quot;",
                    b'\'' => "&#39;",
                    _ => continue,
                };
                if last < idx {
                    self.out.write_all(&text.as_bytes()[last..idx])?;
                }
                self.out.write_all(esc.as_bytes())?;
                last = idx + 1;
            }
            if last < text.len() {
                self.out.write_all(&text.as_bytes()[last..])?;
            }
            writeln!(self.out, "</{tag}>")?;
        } else {
            let gap = if tag.starts_with('h') { "\n" } else { "" };
            writeln!(self.out, "{gap}{text}")?;
        }
        Ok(())
    }
    fn end(self) -> Result<()> {
        if self.html {
            writeln!(self.out, "</main></html>")?;
        }
        Ok(())
    }
}

fn num(value: &Value) -> u64 {
    value.as_u64().unwrap_or_default()
}
fn label(value: &Value) -> &str {
    value.as_str().unwrap_or("—")
}
fn status(value: &str) -> &str {
    match value {
        "success" => "成功",
        "warning" => "有警告",
        "error" => "出错",
        "cancelled" => "已取消",
        "planned" => "计划",
        "completed" => "已完成",
        "notCompleted" => "未完成",
        "conflict" => "冲突",
        "skipped" => "跳过",
        v => v,
    }
}
fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn write(
    out: &mut dyn Write,
    doc: report::Document<'_>,
    format: LogFormat,
) -> Result<()> {
    if format == LogFormat::Json {
        serde_json::to_writer_pretty(out, &doc)?;
        return Ok(());
    }
    let mut page = Page::start(out, format)?;
    let r = doc.values;
    page.line("h1", label(&r["job"]))?;
    let mode = if r["preview"] == true {
        "比较预览"
    } else {
        "同步"
    };
    page.line(
        "p",
        &format!(
            "{mode}　{}　{}　{:.3} 秒",
            status(label(&r["syncResult"])),
            label(&r["startTime"]),
            r["totalTimeSec"].as_f64().unwrap_or_default()
        ),
    )?;
    page.line(
        "p",
        &format!(
            "已完成 {} / {} 项　传输 {} / {} 字节　校验 {} 字节",
            num(&r["processedItems"]),
            num(&r["totalItems"]),
            num(&r["processedBytes"]),
            num(&r["totalBytes"]),
            num(&r["verifiedBytes"])
        ),
    )?;
    page.line(
        "p",
        &format!(
            "计划覆盖 {}　删除 {}　移动 {}　重试 {}　警告 {}　错误 {}",
            num(&r["plannedReplacements"]),
            num(&r["plannedDeletes"]),
            num(&r["plannedMoves"]),
            num(&r["retryCount"]),
            num(&r["warnings"]),
            num(&r["errors"])
        ),
    )?;
    if let Some(err) = r["error"].as_str() {
        page.line("strong", err)?;
    }
    for warning in list(&r["differenceWarnings"])
        .iter()
        .chain(list(&r["recycleWarnings"]))
    {
        page.line("strong", label(warning))?;
    }
    for warning in list(&r["cleanupWarnings"]) {
        page.line("strong", label(warning))?;
    }
    for warning in list(&r["identityWarnings"]) {
        page.line("strong", label(warning))?;
    }
    for stream in list(&r["omittedStreams"]) {
        page.line(
            "strong",
            &format!("ReFS 无法保留备用数据流 {}", label(stream)),
        )?;
    }
    for (i, pair) in list(&r["pairs"]).iter().enumerate() {
        page.line("h2", &format!("第 {} 组", i + 1))?;
        for (side, path) in ["左", "右"].iter().zip(list(&pair["roots"])) {
            page.line("p", &format!("{side}　{}", label(path)))?;
        }
        page.line("p", label(&pair["io"]))?;
    }
    if !list(&r["fileErrors"]).is_empty() {
        page.line("h2", "文件错误")?;
        for entry in list(&r["fileErrors"]) {
            page.line(
                "strong",
                &format!(
                    "[{}]  {}　{}",
                    num(&entry["pair"]),
                    label(&entry["path"]),
                    label(&entry["error"])
                ),
            )?;
        }
    }
    if let Some(items) = doc.items.filter(|items| !items.is_empty()) {
        page.line("h2", "逐项结果")?;
        for entry in items {
            page.line(
                "p",
                &format!(
                    "[{}]  {}　{}　{}　│　{}",
                    entry.pair,
                    status(entry.status),
                    entry.operation,
                    entry.left.as_ref().map_or("—", |s| s.path.as_str()),
                    entry.right.as_ref().map_or("—", |s| s.path.as_str())
                ),
            )?;
        }
    }
    if let Some(excluded) = doc.excluded.filter(|entries| !entries.is_empty()) {
        page.line("h2", "已排除")?;
        for entry in excluded {
            page.line(
                "p",
                &format!(
                    "[{}]  {}　{}",
                    entry.pair + 1,
                    entry.display_path().display(),
                    entry.reason
                ),
            )?;
        }
    }
    page.end()
}

pub(super) fn records(
    out: &mut dyn Write,
    records: &[&crate::model::Record],
    format: LogFormat,
) -> Result<()> {
    let mut page = Page::start(out, format)?;
    page.line("h1", &format!("{} 条运行记录", records.len()))?;
    for record in records {
        page.line("h2", &format!("{}　{}", record.job, record.time))?;
        page.line(if record.error { "strong" } else { "p" }, &record.message)?;
    }
    page.end()
}
