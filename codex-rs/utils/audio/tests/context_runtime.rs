use codex_protocol::models::AudioReference;
use codex_utils_audio::audio_data_url;
use codex_utils_audio::estimate_inline_audio_context_tokens;
use codex_utils_audio::estimate_inline_audio_context_tokens_without_cache;
use codex_utils_audio::estimate_tool_audio_tokens;
use codex_utils_audio::estimate_tool_audio_tokens_without_cache;
use codex_utils_string::approx_token_count;
use tokio::runtime::Builder;

fn pcm16_wav(rate: u32, frames: u32) -> Vec<u8> {
    let data_len = frames * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + data_len).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 2).to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, 0);
    wav
}

#[test]
fn inline_context_and_tool_estimates_on_supported_runtime_flavors() {
    let single = Builder::new_current_thread().build().unwrap();
    let multi = Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    let mut pcm = pcm16_wav(24_000, 24_001);
    let valid = audio_data_url("audio/wav", &pcm);
    let short_size = (pcm.len() - 12) as u32;
    pcm[4..8].copy_from_slice(&short_size.to_le_bytes());
    let short = audio_data_url("audio/wav", &pcm);
    let truncated = audio_data_url("audio/wav", &pcm[..38]);
    let garbage = audio_data_url("audio/mpeg", &[0; 48_000]);
    let long_clip = audio_data_url("audio/wav", &pcm16_wav(1, 1_201));
    assert!(approx_token_count(&short) > 12_000);
    assert!(approx_token_count(&garbage) > 12_000);
    for (label, url, expected_context, expected_tool) in [
        ("valid", &valid, 11, 11),
        ("short RIFF size", &short, 11, approx_token_count(&short)),
        (
            "truncated header",
            &truncated,
            approx_token_count(&truncated),
            approx_token_count(&truncated),
        ),
        (
            "large garbage",
            &garbage,
            12_000,
            approx_token_count(&garbage),
        ),
        ("measured long clip", &long_clip, 12_010, 12_010),
    ] {
        let audio = AudioReference::Inline {
            audio_url: url.clone(),
        };
        single.block_on(async {
            assert_eq!(
                estimate_inline_audio_context_tokens_without_cache(url),
                expected_context,
                "{label}"
            );
            assert_eq!(
                estimate_tool_audio_tokens_without_cache(&audio),
                expected_tool,
                "{label}"
            );
        });
        multi.block_on(async {
            // The first estimate can populate the audio duration cache.
            assert_eq!(
                estimate_inline_audio_context_tokens(url),
                expected_context,
                "{label}"
            );
            assert_eq!(estimate_tool_audio_tokens(&audio), expected_tool, "{label}");
            assert_eq!(
                estimate_inline_audio_context_tokens(url),
                expected_context,
                "{label}"
            );
        });
    }
}
