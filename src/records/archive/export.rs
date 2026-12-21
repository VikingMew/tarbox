//! Extract only bytes already verified against the independent witness.
//! Record paths are data, never host filesystem paths.
use super::*;
use std::io::{BufReader, BufWriter, Read};

#[derive(clap::Args)]
pub struct Export {
    #[command(flatten)]
    trust: Trust,
    /// New private directory for the verified review bundle.
    #[arg(long)]
    output: PathBuf,
    /// Render the printable report with WeasyPrint.
    #[arg(long)]
    pdf: bool,
}

use crate::audit::csv;
fn escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
fn describe(event: &Event) -> [&str; 7] {
    let b = &event.body;
    let d = &b["details"];
    let change = if d["change"].is_object() { &d["change"] } else { d };
    [
        b["recorded_at"].as_str().unwrap_or_default(),
        b["actor"]["display_name"].as_str().unwrap_or_default(),
        b["operation"].as_str().unwrap_or_default(),
        b["outcome"].as_str().unwrap_or_default(),
        d["version_id"].as_str().unwrap_or_default(),
        change["path"].as_str().unwrap_or_default(),
        d["meaning"]
            .as_str()
            .or_else(|| change["reason"]["description"].as_str())
            .or_else(|| d["error"].as_str())
            .unwrap_or_default(),
    ]
}

fn inventory(folder: &Path) -> Result<BTreeMap<String, Value>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let mut digest = Sha256::new();
        let mut reader = BufReader::new(fs::File::open(&path)?);
        let mut buf = [0; 65536];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
        }
        files.insert(
            entry.file_name().to_string_lossy().into_owned(),
            json!({"bytes":entry.metadata()?.len().to_string(),"sha256":hex(&digest.finalize())}),
        );
    }
    Ok(files)
}

impl Export {
    pub fn run(self) -> Result<()> {
        ensure!(!self.output.try_exists()?, "Output already exists");
        let parent =
            self.output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let staging = tempfile::tempdir_in(parent)?;
        let dir = staging.path();
        let mut events = BufWriter::new(fs::File::create(dir.join("events.jsonl"))?);
        let mut table = BufWriter::new(fs::File::create(dir.join("events.csv"))?);
        let mut report = BufWriter::new(fs::File::create(dir.join("report.html"))?);
        table.write_all(
            b"seq,recorded_at_utc,actor,operation,outcome,version_id,path,meaning_or_reason\r\n",
        )?;
        report.write_all(include_bytes!("report.html"))?;
        writeln!(
            report,
            "<h1>Record audit</h1><p>Tenant <code>{}</code></p><p>All witnessed events in ledger order. Times in UTC. See events.jsonl for complete metadata and the original statements.</p>",
            self.trust.tenant_id
        )?;
        let mut records = 0;
        let cursor=self.trust.scan_with(|items,receipt|{
            let first=items[0].event.seq;
            fs::write(dir.join(format!("batch-{first:020}.json")),jcs(&items)?)?;
            fs::write(dir.join(format!("receipt-{first:020}.json")),jcs(receipt)?)?;
            for item in items{
                let e=&item.event;
                if let Some(p)=&item.record{
                    let id:Uuid=serde_json::from_value(p.manifest["version_id"].clone())?;
                    publish(&dir.join(format!("{id}.bin")),&STANDARD.decode(&p.data)?)?;
                    publish(&dir.join(format!("{id}.manifest.json")),&jcs(&p.manifest)?)?;
                    records+=1;
                }
                events.write_all(&jcs(e)?)?;
                events.write_all(b"\n")?;
                let row=describe(e);
                write!(table,"{},{}\r\n",e.seq,row.map(csv).join(","))?;
                let [time,actor,operation,outcome,version,path,meaning]=row.map(escape);
                let class=match outcome.as_str(){
                    "failure"=>"failed",
                    _=>"event"
                };
                write!(report,"<article class='{class}'><header>#{:06} &nbsp; {operation} / {outcome}</header><p>{actor} · {time}</p>",e.seq)?;
                if !version.is_empty(){write!(report,"<code>{version}</code> ")?;}
                if !path.is_empty() || !meaning.is_empty(){write!(report,"<p>{path} {meaning}</p>")?;}
                writeln!(report,"</article>")?;
            }
            Ok(())
        })?;
        self.trust.require_latest(&cursor)?;
        writeln!(
            report,
            "<h2>Verified range</h2><p>1–{} · {} versions</p><p>Last receipt</p><code>{}</code></body></html>",
            cursor.seq, records, cursor.previous
        )?;
        events.flush()?;
        table.flush()?;
        report.flush()?;
        if self.pdf {
            let status = std::process::Command::new("weasyprint")
                .current_dir(dir)
                .args(["report.html", "report.pdf"])
                .status()
                .context("PDF export requires WeasyPrint")?;
            ensure!(status.success(), "PDF rendering failed");
        }
        let manifest = json!({"format":"tarbox.review.v2","tenant_id":self.trust.tenant_id,
            "scope":"all witnessed events","time_zone":"UTC","first":"1","last":cursor.seq.to_string(),
            "records":records,"receipt_hash":cursor.previous,"files":inventory(dir)?});
        fs::write(dir.join("inventory.json"), jcs(&manifest)?)?;
        fs::rename(dir, &self.output)?;
        println!(
            "{}",
            json!({"through":cursor.seq.to_string(),"inventory_sha256":hash(&jcs(&manifest)?)})
        );
        Ok(())
    }
}
