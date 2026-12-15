use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{net::TcpListener, process::Command, time::Duration};
use tungstenite::Message;

#[test]
fn wav_stream_transcript_interrupt_and_resume() {
    let env = oxa_fake::TestEnv::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ws = tungstenite::accept(tcp).unwrap();
        let mut read = || serde_json::from_str::<Value>(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(read()["type"], "session.update");
        let mut received = Vec::new();
        loop {
            let v = read();
            if v["type"] == "input_audio_buffer.commit" {
                break;
            }
            assert_eq!(v["type"], "input_audio_buffer.append");
            received.extend(STANDARD.decode(v["audio"].as_str().unwrap()).unwrap());
        }
        assert_eq!(received, [1, 0].repeat(1440));
        assert_eq!(read()["type"], "response.create");
        for kind in ["response.created", "input_audio_buffer.speech_started"] {
            ws.send(Message::text(json!({"type":kind}).to_string())).unwrap();
        }
        let cancel: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(cancel["type"], "response.cancel");
        for event in [
            json!({"type":"response.audio.delta","delta":"AAAAAA=="}),
            json!({"type":"response.done","response":{"status":"cancelled"}}),
            json!({"type":"response.created"}),
            json!({"type":"response.output_audio_transcript.delta","delta":"hello!"}),
            json!({"type":"response.output_audio.delta","delta":STANDARD.encode([7,0,8,0])}),
            json!({"type":"response.done","response":{"status":"completed"}}),
        ] {
            ws.send(Message::text(event.to_string())).unwrap();
        }
    });
    let mut wav = hound::WavWriter::create(
        env.work().join("in.wav"),
        hound::WavSpec {
            channels: 1,
            sample_rate: 24000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for _ in 0..1440 {
        wav.write_sample(1i16).unwrap()
    }
    wav.finalize().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_oxa"))
        .env_clear()
        .envs(env.envs(&base))
        .current_dir(env.work())
        .args([
            "voice",
            "--model",
            "test",
            "--input-wav",
            "in.wav",
            "--output-wav",
            "out.wav",
        ])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{log}");
    server.join().unwrap();
    for mark in ["hello!", "TTFA", "RTF", "interrupted"] {
        assert!(log.contains(mark), "{log}")
    }
    assert_eq!(
        hound::WavReader::open(env.work().join("out.wav"))
            .unwrap()
            .samples::<i16>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        [7, 8]
    );
}

#[test]
fn http_speech_round_trip_uses_the_same_configured_base() {
    use std::io::{BufRead, BufReader, Read, Write};
    let env = oxa_fake::TestEnv::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let input = env.work().join("reference.wav");
    let mut wav = hound::WavWriter::create(
        &input,
        hound::WavSpec {
            channels: 1,
            sample_rate: 24000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    wav.write_sample(9i16).unwrap();
    wav.finalize().unwrap();
    let pcm = std::fs::read(&input).unwrap();
    let server = std::thread::spawn(move || {
        for path in ["speech", "transcriptions"] {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut stream = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(stream.read_line(&mut headers).unwrap() > 0);
            }
            assert!(headers.starts_with(&format!("POST /v1/audio/{path} ")));
            let len = headers
                .lines()
                .find_map(|s| s.strip_prefix("Content-Length: "))
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let mut body = vec![0; len];
            stream.read_exact(&mut body).unwrap();
            let answer: &[u8] = if path == "speech" {
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["input"], "hello");
                assert_eq!(request["response_format"], "wav");
                &pcm
            } else {
                assert!(headers.contains("multipart/form-data"));
                assert!(body.windows(pcm.len()).any(|w| w == pcm));
                br#"{"text":"heard you"}"#
            };
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            )
            .unwrap();
            socket.write_all(answer).unwrap();
        }
    });
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_oxa"))
            .env_clear()
            .envs(env.envs(&base))
            .current_dir(env.work())
            .args(["voice", "--model", "test"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    run(&["--speech", "hello", "--output-wav", "out.wav"]);
    assert_eq!(
        std::fs::read(input).unwrap(),
        std::fs::read(env.work().join("out.wav")).unwrap()
    );
    assert!(run(&["--transcribe", "--input-wav", "out.wav"]).contains("heard you"));
    server.join().unwrap();
}
