//! Duplex 24 kHz PCM. Keep the microphone off until the endpoint accepts the connection.
use base64::{engine::general_purpose::STANDARD, Engine};
use oxa_config::Env;
use oxa_engine::media::{multipart, Media};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};
use tungstenite::{
    client::{connect_with_config, IntoClientRequest},
    stream::MaybeTlsStream,
    Message,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const HELP: &str = "oxa voice [--model ID] [--ptt] [--input-wav FILE] [--output-wav FILE]
oxa voice --speech TEXT --model ID --output-wav FILE [--voice NAME]
oxa voice --transcribe --model ID --input-wav FILE
Realtime uses 24 kHz mono 16-bit WAV. Enter toggles push-to-talk. Type q and Enter to leave.";
const RATE: u32 = 24000;

struct Device(Child);
impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// The device can consume slower than the server produces. Keep its blocking
/// writes off the socket thread so that speech events can interrupt playback.
/// Dropping the device on interruption closes the pipe and discards queued PCM.
struct Playback {
    device: Device,
    pcm: mpsc::Sender<Vec<u8>>,
    worker: std::thread::JoinHandle<io::Result<()>>,
}

impl Playback {
    fn start() -> Result<Self> {
        let mut device = device(false)?;
        let mut pipe = device.0.stdin.take().ok_or("No playback pipe")?;
        let (pcm, rx) = mpsc::channel::<Vec<u8>>();
        let worker = std::thread::spawn(move || {
            for samples in rx {
                pipe.write_all(&samples)?;
            }
            Ok(())
        });
        Ok(Self { device, pcm, worker })
    }

    fn finish(mut self) -> Result<()> {
        drop(self.pcm);
        self.worker.join().map_err(|_| "Audio writer stopped")??;
        if !self.device.0.wait()?.success() {
            return Err("Audio playback failed".into());
        }
        Ok(())
    }
}

fn device(record: bool) -> Result<Device> {
    let choices = if record {
        [
            "pw-record --rate=24000 --channels=1 --format=s16 -",
            "arecord -q -t raw -f S16_LE -r 24000 -c 1",
            "rec -q -r 24000 -c 1 -b 16 -e signed-integer -t raw -",
        ]
    } else {
        [
            "pw-play --rate=24000 --channels=1 --format=s16 -",
            "aplay -q -t raw -f S16_LE -r 24000 -c 1",
            "play -q -r 24000 -c 1 -b 16 -e signed-integer -t raw -",
        ]
    };
    for choice in choices {
        let mut words = choice.split_whitespace();
        let mut cmd = Command::new(words.next().unwrap());
        cmd.args(words);
        if record {
            cmd.stdout(Stdio::piped()).stdin(Stdio::null());
        } else {
            cmd.stdin(Stdio::piped());
        }
        if let Ok(child) = cmd.spawn() {
            return Ok(Device(child));
        }
    }
    Err("Install PipeWire, ALSA utilities or SoX, or use WAV files".into())
}
fn wav(path: &str) -> Result<Vec<u8>> {
    let mut reader = hound::WavReader::open(path)?;
    if reader.spec() != spec() {
        return Err("Expected mono PCM16 at 24000 Hz".into());
    }
    let mut bytes = Vec::new();
    for s in reader.samples::<i16>() {
        bytes.extend_from_slice(&s?.to_le_bytes());
    }
    if bytes.is_empty() {
        return Err("Empty WAV".into());
    }
    Ok(bytes)
}
fn spec() -> hound::WavSpec {
    hound::WavSpec {
        sample_rate: RATE,
        channels: 1,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    }
}
fn meter(data: &[u8]) -> String {
    let peak = data
        .chunks_exact(2)
        .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs())
        .max()
        .unwrap_or(0);
    let n = usize::from(peak) * 16 / 32768;
    format!("{}{}", "▰".repeat(n), "·".repeat(16 - n))
}
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

pub fn run(args: &[String], env: &Env, hud: &mut dyn Write) -> Result<()> {
    let mut input = None;
    let mut output = None;
    let mut model = None;
    let mut speech = None;
    let mut transcribe = false;
    let mut ptt = false;
    let mut voice = None;
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        let mut val = || iter.next().ok_or("Missing voice option value");
        match arg {
            "--help" | "-h" => {
                writeln!(hud, "{HELP}")?;
                return Ok(());
            }
            "--model" => model = Some(val()?),
            "--voice" => voice = Some(val()?),
            "--input-wav" => input = Some(val()?),
            "--output-wav" => output = Some(val()?),
            "--speech" => speech = Some(val()?),
            "--transcribe" => transcribe = true,
            "--ptt" => ptt = true,
            _ => return Err(HELP.into()),
        }
    }
    let dirs = oxa_config::dirs_from_env(env, None)?;
    let (models, _) = oxa_config::ModelsConfig::load(&dirs, env);
    let endpoint = crate::dispatch::default_endpoint(&models)?;
    let base = if models.unconfigured {
        oxa_engine::LOCAL_API
    } else {
        endpoint.base_url.trim_end_matches('/')
    };
    crate::netguard::check_endpoint(base)?;
    let media = Media::new(base, endpoint.api_key.clone())?;
    let model = match model {
        Some(m) => m.to_owned(),
        None => media.model(if transcribe {
            &["transcription"]
        } else if speech.is_some() {
            &["speech"]
        } else {
            &["realtime", "audio"]
        })?,
    };
    if let Some(text) = speech {
        let path = output.ok_or("Specify --output-wav")?;
        let bytes = media.send(
            "/audio/speech",
            "application/json",
            &serde_json::to_vec(
                &json!({"model":model,"input":text,"voice":voice.unwrap_or("alloy"),"response_format":"wav"}),
            )?,
        )?;
        hound::WavReader::new(bytes.as_slice())?;
        std::fs::write(path, bytes)?;
        return Ok(());
    }
    if transcribe {
        let bytes = std::fs::read(input.ok_or("Specify --input-wav")?)?;
        let (mime, body) = multipart(&[("model", &model)], "file", "input.wav", "audio/wav", &bytes);
        let response: Value = serde_json::from_slice(&media.send("/audio/transcriptions", &mime, &body)?)?;
        writeln!(
            hud,
            "{}",
            clean(response["text"].as_str().ok_or("Missing transcript")?)
        )?;
        return Ok(());
    }
    let file = input.map(wav).transpose()?;
    let encoded: String = model
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let root = base.replacen("http", "ws", 1);
    let version = if base.ends_with("/v1") { "" } else { "/v1" };
    let mut request = format!("{root}{version}/realtime?model={encoded}").into_client_request()?;
    if let Some(key) = endpoint.api_key {
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {key}").parse()?);
    }
    let (mut ws, _) = connect_with_config(request, None, 0)?;
    let tcp = match ws.get_mut() {
        MaybeTlsStream::Plain(t) => t,
        MaybeTlsStream::Rustls(t) => &mut t.sock,
        _ => return Err("Unsupported stream".into()),
    };
    tcp.set_read_timeout(Some(Duration::from_millis(20)))?;
    let mut writer = output
        .map(|path| hound::WavWriter::create(path, spec()))
        .transpose()?;
    let manual = ptt || file.is_some();
    let detection = if manual {
        Value::Null
    } else {
        json!({"type":"server_vad","interrupt_response":false})
    };
    let pcm = json!({"type":"audio/pcm","rate":RATE});
    let mut session = json!({
        "type":"realtime","output_modalities":["audio"],
        "audio":{"input":{"format":pcm,"turn_detection":detection},"output":{"format":pcm}}
    });
    if let Some(name) = voice {
        session["audio"]["output"]["voice"] = json!(name)
    }
    macro_rules! send{($($t:tt)*)=>{ws.send(Message::text(json!($($t)*).to_string()))?}}
    send!({"type":"session.update","session":session});
    writeln!(
        hud,
        "◉ {}  •  {}  •  q + Enter to leave",
        clean(&model),
        if file.is_some() {
            "WAV"
        } else if ptt {
            "Enter to talk / send"
        } else {
            "listening · VAD"
        }
    )?;
    let (tx, rx) = mpsc::sync_channel(6);
    let (keys, commands) = mpsc::channel();
    let mut capture = None;
    let mut player: Option<Playback> = None;
    let mut transcript = String::new();
    let mut sending = !ptt || file.is_some();
    let mut start = Instant::now();
    let mut active = false;
    let mut interrupted = false;
    let mut audio_len = 0;
    let mut last_event = Instant::now();
    if let Some(bytes) = file {
        for chunk in bytes.chunks(960) {
            send!({"type":"input_audio_buffer.append","audio":STANDARD.encode(chunk)});
        }
        send!({"type":"input_audio_buffer.commit"});
        start = Instant::now();
        send!({"type":"response.create"});
    } else {
        let mut mic = device(true)?;
        let mut stream = mic.0.stdout.take().unwrap();
        capture = Some(mic);
        std::thread::spawn(move || loop {
            let mut bytes = [0; 960];
            if stream.read_exact(&mut bytes).is_err() || tx.send(bytes).is_err() {
                break;
            }
        });
        std::thread::spawn(move || {
            for line in io::stdin().lock().lines().map_while(|l| l.ok()) {
                if keys.send(line).is_err() {
                    break;
                }
            }
        });
    }
    loop {
        if capture.is_some() {
            match commands.try_recv() {
                Ok(line) if line.trim() == "q" => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
                Ok(_) if ptt => {
                    sending = !sending;
                    if sending {
                        player = None;
                        if active {
                            send!({"type":"response.cancel"});
                            interrupted = true;
                        }
                        writeln!(hud, "● recording")?;
                    } else {
                        send!({"type":"input_audio_buffer.commit"});
                        start = Instant::now();
                        send!({"type":"response.create"});
                    }
                }
                _ => {}
            }
            match rx.try_recv() {
                Ok(bytes) if sending => {
                    send!({"type":"input_audio_buffer.append","audio":STANDARD.encode(bytes)});
                    if !active {
                        write!(hud, "\r◉ mic  {}", meter(&bytes))?;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Err("Microphone closed".into()),
                _ => {}
            }
        }
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
            {
                if input.is_some() && last_event.elapsed() > Duration::from_secs(120) {
                    return Err("Realtime server stopped responding".into());
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        last_event = Instant::now();
        if msg.is_close() {
            return Err("Realtime server closed the session".into());
        }
        if !msg.is_text() {
            continue;
        }
        let event: Value = serde_json::from_str(msg.to_text()?)?;
        match event["type"].as_str().unwrap_or_default() {
            "input_audio_buffer.speech_started" => {
                player = None;
                if active && !interrupted {
                    send!({"type":"response.cancel"});
                    interrupted = true;
                    writeln!(hud, "\n↯ interrupted")?;
                }
            }
            "input_audio_buffer.speech_stopped" => start = Instant::now(),
            "response.created" => {
                active = true;
                interrupted = false;
                audio_len = 0;
                transcript.clear();
            }
            "response.audio.delta" | "response.output_audio.delta" if !interrupted => {
                active = true;
                let pcm = STANDARD.decode(event["delta"].as_str().ok_or("Missing PCM")?)?;
                if pcm.len() % 2 != 0 {
                    return Err("Truncated PCM16 sample".into());
                }
                if audio_len == 0 {
                    writeln!(hud, "\n▶ TTFA {} ms", start.elapsed().as_millis())?
                }
                audio_len += pcm.len();
                write!(
                    hud,
                    "\r▶ {}  {:.2} s  {}",
                    meter(&pcm),
                    audio_len as f64 / 48000.,
                    transcript
                )?;
                if let Some(w) = &mut writer {
                    for sample in pcm.chunks_exact(2) {
                        w.write_sample(i16::from_le_bytes([sample[0], sample[1]]))?
                    }
                } else {
                    if player.is_none() {
                        player = Some(Playback::start()?);
                    }
                    if let Some(playback) = &player {
                        playback.pcm.send(pcm).map_err(|_| "Speaker closed")?;
                    }
                }
            }
            "response.audio_transcript.delta"
            | "response.output_audio_transcript.delta"
            | "response.output_text.delta"
            | "conversation.item.input_audio_transcription.delta" => {
                if !interrupted {
                    let delta = clean(event["delta"].as_str().unwrap_or_default());
                    write!(hud, "{delta}")?;
                    transcript.push_str(&delta);
                    if transcript.len() > 128 {
                        if let Some((i, _)) = transcript.char_indices().rev().nth(63) {
                            transcript.drain(..i);
                        }
                    }
                }
            }
            "conversation.item.input_audio_transcription.completed" => writeln!(
                hud,
                "\nYou › {}",
                clean(event["transcript"].as_str().unwrap_or_default())
            )?,
            "response.done" => {
                active = false;
                if event["response"]["status"] == "failed" {
                    return Err("Realtime response failed".into());
                }
                if interrupted {
                    interrupted = false;
                    continue;
                }
                if audio_len > 0 {
                    writeln!(
                        hud,
                        "\n✓ RTF {:.2}  •  ready",
                        start.elapsed().as_secs_f64() * 48000. / audio_len as f64
                    )?;
                }
                if input.is_some() {
                    if audio_len == 0 {
                        return Err("No audio in response".into());
                    }
                    break;
                }
            }
            "error" => {
                return Err(format!(
                    "Realtime error {}",
                    clean(event["error"]["code"].as_str().unwrap_or("unknown"))
                )
                .into())
            }
            _ => {}
        }
        hud.flush()?;
    }
    if let Some(w) = writer {
        w.finalize()?
    }
    if let Some(player) = player {
        player.finish()?;
    }
    let _ = ws.close(None);
    Ok(())
}
