//! Streams from a real Muse through Windows and measures lost and late data.
//!
//! Raw notifications are saved, so a result can be checked again offline.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use emu_bt::continuity::Lateness;
use emu_bt::muse::{Decoder, EEG_HZ, Model};

const USAGE: &str = "Usage: muse-stream --seconds N --save FILE [--fast]
       muse-stream --replay FILE";
/// Silence longer than this is reported as a stall.
const STALL_SECONDS: f64 = 0.5;
const MAX_SECONDS: u64 = 6 * 3600;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Stream {
        seconds: u64,
        save: PathBuf,
        fast: bool,
    },
    Replay(PathBuf),
}

fn parse(args: &[String]) -> Result<Command, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let (words, fast) = match words.as_slice() {
        [rest @ .., "--fast"] => (rest, true),
        all => (all, false),
    };
    match words {
        ["--replay", file] if !fast => Ok(Command::Replay(file.into())),
        ["--seconds", seconds, "--save", file] => seconds
            .parse()
            .ok()
            .filter(|n| (1..=MAX_SECONDS).contains(n))
            .map(|seconds| Command::Stream {
                seconds,
                save: file.into(),
                fast,
            })
            .ok_or_else(|| format!("--seconds must be 1 to {MAX_SECONDS}")),
        _ => Err(USAGE.to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = parse(&args).and_then(|command| match command {
        Command::Stream {
            seconds,
            save,
            fast,
        } => stream(seconds, &save, fast),
        Command::Replay(file) => replay(&file).map_err(|e| format!("{}: {e}", file.display())),
    });
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// One saved notification.
#[derive(Debug, PartialEq, Eq)]
struct Record {
    micros: u64,
    short_id: u16,
    data: Vec<u8>,
}

impl Record {
    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        let length = u16::try_from(self.data.len()).map_err(io::Error::other)?;
        out.write_all(&self.micros.to_le_bytes())?;
        out.write_all(&self.short_id.to_le_bytes())?;
        out.write_all(&length.to_le_bytes())?;
        out.write_all(&self.data)
    }

    /// Returns `None` at the end of the file.
    fn read(input: &mut impl Read) -> io::Result<Option<Self>> {
        let mut first = [0; 1];
        if input.read(&mut first)? == 0 {
            return Ok(None);
        }
        let mut rest = [0; 11];
        input.read_exact(&mut rest)?;
        let [a, b, c, d, e, f, g, id0, id1, len0, len1] = rest;
        let mut data = vec![0; u16::from_le_bytes([len0, len1]).into()];
        input.read_exact(&mut data)?;
        Ok(Some(Self {
            micros: u64::from_le_bytes([first[0], a, b, c, d, e, f, g]),
            short_id: u16::from_le_bytes([id0, id1]),
            data,
        }))
    }
}

/// Everything measured about a stream so far.
struct Report {
    decoder: Decoder,
    lateness: Lateness,
    first_eeg: Option<f64>,
    last_eeg: f64,
    longest_silence: f64,
    stalls: u32,
    notifications: u64,
    bytes: u64,
}

impl Report {
    fn new(model: Model) -> Self {
        Self {
            decoder: Decoder::new(model),
            lateness: Lateness::default(),
            first_eeg: None,
            last_eeg: 0.0,
            longest_silence: 0.0,
            stalls: 0,
            notifications: 0,
            bytes: 0,
        }
    }

    fn add(&mut self, record: &Record) {
        self.notifications += 1;
        self.bytes += record.data.len() as u64;
        let arrived = record.micros as f64 / 1e6;
        let found = self.decoder.push(record.short_id, &record.data);
        for eeg in &found {
            self.lateness.record(eeg.segment, eeg.seconds, arrived);
        }
        if found.is_empty() {
            return;
        }
        if self.first_eeg.is_some() {
            let silence = arrived - self.last_eeg;
            self.longest_silence = self.longest_silence.max(silence);
            self.stalls += u32::from(silence > STALL_SECONDS);
        }
        self.first_eeg.get_or_insert(arrived);
        self.last_eeg = arrived;
    }

    fn progress(&self) -> String {
        let eeg = self.decoder.eeg();
        format!(
            "{:>6.0} s  received {:>8.0}  missing {:>6.0} ({:.3}%)  longest silence {:.0} ms  battery {}",
            self.last_eeg,
            eeg.received,
            eeg.missing,
            eeg.lost_percent(),
            self.longest_silence * 1e3,
            self.battery()
        )
    }

    fn battery(&self) -> String {
        self.decoder
            .battery_percent
            .map_or("unknown".to_owned(), |b| format!("{b:.0}%"))
    }

    fn print(&self) {
        let eeg = self.decoder.eeg();
        let Some(first) = self.first_eeg else {
            println!("No EEG arrived.");
            return;
        };
        let seconds = self.last_eeg - first;
        println!("\nEEG time            {seconds:.1} s");
        println!(
            "Samples per channel {:.0} received, {:.0} missing ({:.4}% lost)",
            eeg.received,
            eeg.missing,
            eeg.lost_percent()
        );
        println!(
            "Rate                {:.2} Hz received of {EEG_HZ} Hz",
            eeg.received / seconds
        );
        println!("Late or repeated    {}, restarts {}", eeg.late, eeg.resyncs);
        println!(
            "Damaged packets     {}, unknown tags {}",
            self.decoder.malformed, self.decoder.unknown_tags
        );
        println!(
            "Silence             longest {:.0} ms, {} over {:.0} ms",
            self.longest_silence * 1e3,
            self.stalls,
            STALL_SECONDS * 1e3
        );
        if let Some(late) = self.lateness.summary() {
            println!(
                "Extra delay         median {:.0} ms, 99% under {:.0} ms, worst {:.0} ms",
                late.median_ms, late.p99_ms, late.max_ms
            );
        }
        println!(
            "Traffic             {} notifications, {:.1} kB/s",
            self.notifications,
            self.bytes as f64 / seconds / 1e3
        );
        println!("Battery             {}", self.battery());
    }
}

fn replay(file: &Path) -> io::Result<()> {
    let mut input = BufReader::new(File::open(file)?);
    let mut records = Vec::new();
    while let Some(record) = Record::read(&mut input)? {
        records.push(record);
    }
    let ids: Vec<u16> = records.iter().map(|r| r.short_id).collect();
    let mut report = Report::new(Model::detect(&ids));
    records.iter().for_each(|record| report.add(record));
    report.print();
    Ok(())
}

#[cfg(not(windows))]
fn stream(_seconds: u64, _save: &Path, _fast: bool) -> Result<(), String> {
    Err("Streaming works on Windows only.".to_owned())
}

#[cfg(windows)]
use live::stream;

#[cfg(windows)]
mod live {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    use emu_bt::advert::{Address, ServiceId};
    use emu_bt::link::{Link, LinkError, LinkEvent};
    use emu_bt::muse;
    use emu_bt::scanner::{ScanEvent, Scanner};

    use super::{BufWriter, File, Model, Path, Record, Report, Write};

    const SCAN_TIME: Duration = Duration::from_secs(20);
    const COMMAND_GAP: Duration = Duration::from_millis(200);
    const PROGRESS_EVERY: Duration = Duration::from_secs(60);
    const MUSE_SERVICE: ServiceId = ServiceId::Short(0xFE8D);

    pub fn stream(seconds: u64, save: &Path, fast: bool) -> Result<(), String> {
        let address = find_muse()?;
        println!("Connecting to {address}...");
        let started = Instant::now();
        let mut link = Link::open(address, muse::SERVICE).map_err(|e| e.to_string())?;
        let ids = muse_characteristics(&link).map_err(|e| e.to_string())?;
        let model = Model::detect(&ids);
        println!(
            "Connected in {:.1} s. Model: {model:?}.",
            started.elapsed().as_secs_f64()
        );

        // Never overwrite an earlier recording.
        let mut out = File::create_new(save)
            .map(BufWriter::new)
            .map_err(|e| format!("{}: {e}", save.display()))?;
        if fast {
            link.request_fast_connection().map_err(|e| e.to_string())?;
        }
        start_headset(&link, model, &ids).map_err(|e| e.to_string())?;

        let mut report = Report::new(model);
        let outcome = receive(&link, seconds, &mut out, &mut report);
        // Saved data stays useful even when the stream ended early.
        out.flush().map_err(|e| e.to_string())?;
        if let (Ok(interval), Ok(packet)) = (link.connection_interval_ms(), link.max_packet_bytes())
        {
            println!("Connection interval {interval} ms, packets up to {packet} bytes.");
        }
        if let Err(error) = send(&link, "h") {
            eprintln!("Could not pause the headset: {error}");
        }
        report.print();
        outcome
    }

    fn find_muse() -> Result<Address, String> {
        println!("Looking for a Muse...");
        let scanner = Scanner::start().map_err(|e| format!("Could not start scanning: {e}"))?;
        let deadline = Instant::now() + SCAN_TIME;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match scanner.events().recv_timeout(left) {
                Ok(ScanEvent::Advert(ad)) if ad.services().contains(&MUSE_SERVICE) => {
                    return Ok(ad.address);
                }
                Ok(ScanEvent::Stopped(e)) => {
                    return Err(format!("Windows stopped scanning: {e:?}"));
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        Err("No Muse found. Turn it on and disconnect it from your phone.".to_owned())
    }

    fn muse_characteristics(link: &Link) -> Result<Vec<u16>, LinkError> {
        let ids = link.characteristic_ids()?;
        Ok(ids.into_iter().filter_map(muse::short_id).collect())
    }

    fn send(link: &Link, text: &str) -> Result<(), LinkError> {
        link.write(muse::characteristic(muse::CONTROL), &muse::command(text))
    }

    fn start_headset(link: &Link, model: Model, available: &[u16]) -> Result<(), LinkError> {
        // Athena does not stream unless control is subscribed first.
        link.subscribe(muse::characteristic(muse::CONTROL))?;
        for id in model.sensors().iter().filter(|id| available.contains(id)) {
            link.subscribe(muse::characteristic(*id))?;
        }
        for text in model.start_commands() {
            send(link, text)?;
            std::thread::sleep(COMMAND_GAP);
        }
        Ok(())
    }

    fn receive(
        link: &Link,
        seconds: u64,
        out: &mut impl Write,
        report: &mut Report,
    ) -> Result<(), String> {
        let start = Instant::now();
        let end = start + Duration::from_secs(seconds);
        let mut next_progress = start + PROGRESS_EVERY;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match link.events().recv_timeout(left) {
                Ok(LinkEvent::Notification {
                    at,
                    characteristic,
                    data,
                }) => {
                    let Some(short_id) = muse::short_id(characteristic) else {
                        continue;
                    };
                    let record = Record {
                        micros: at.saturating_duration_since(start).as_micros() as u64,
                        short_id,
                        data,
                    };
                    record
                        .write(out)
                        .map_err(|e| format!("Could not save: {e}"))?;
                    report.add(&record);
                }
                Ok(LinkEvent::Unreadable(e)) => eprintln!("Unreadable notification: {e}"),
                Ok(LinkEvent::Disconnected) => {
                    let after = start.elapsed().as_secs();
                    return Err(format!("The headset disconnected after {after} s."));
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Err("Events ended.".to_owned()),
            }
            if Instant::now() >= next_progress {
                println!("{}", report.progress());
                next_progress += PROGRESS_EVERY;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(words: &[&str]) -> Result<Command, String> {
        parse(&words.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn reads_stream_and_replay_commands() {
        assert_eq!(
            parse_words(&["--seconds", "30", "--save", "a.bin", "--fast"]),
            Ok(Command::Stream {
                seconds: 30,
                save: "a.bin".into(),
                fast: true
            })
        );
        assert_eq!(
            parse_words(&["--replay", "a.bin"]),
            Ok(Command::Replay("a.bin".into()))
        );
        assert!(parse_words(&["--seconds", "0", "--save", "a"]).is_err());
        assert!(parse_words(&[]).is_err());
    }

    #[test]
    fn saved_records_read_back_unchanged() {
        let records = [(1_800_000_000, 0x13, vec![1, 2, 3]), (2, 1, vec![])].map(
            |(micros, short_id, data)| Record {
                micros,
                short_id,
                data,
            },
        );
        let mut file = Vec::new();
        for record in &records {
            record.write(&mut file).expect("writes to memory");
        }
        let mut input = file.as_slice();
        for record in &records {
            let read = Record::read(&mut input).expect("reads");
            assert_eq!(read.as_ref(), Some(record));
        }
        assert_eq!(Record::read(&mut input).expect("reads"), None);
    }

    #[test]
    fn a_cut_off_file_is_an_error_not_an_end() {
        assert!(Record::read(&mut [1u8, 2, 3].as_slice()).is_err());
    }
}
