#![cfg(target_os = "macos")]

use rust_local_ai::{detect, GenerationConfig};

/// Requires a compatible Apple-silicon Mac with Apple Intelligence enabled
/// and its system model fully prepared. Kept out of ordinary hardware-neutral
/// CI deliberately.
#[tokio::test]
#[ignore = "requires a ready Apple Foundation Models runtime"]
async fn apple_foundation_models_generates_text() -> rust_local_ai::Result<()> {
    let model = detect().await?;
    let availability = model.availability().await;
    assert!(availability.available, "{availability:?}");
    assert!(model.capabilities().await.text_generation);

    let session = model
        .open_session(Some("Reply with exactly: ready"))
        .await?;
    session.add_query_chunk("Are you operational?").await?;
    let response = session.generate(GenerationConfig::default()).await?;
    assert!(!response.text.trim().is_empty());
    session.close().await
}

#[tokio::test]
#[ignore = "requires a ready Apple Foundation Models runtime"]
async fn apple_foundation_models_streams_deltas() -> rust_local_ai::Result<()> {
    use futures_util::StreamExt;

    let model = detect().await?;
    assert!(model.capabilities().await.streaming);
    let session = model.open_session(Some("Answer in one sentence.")).await?;
    session.add_query_chunk("Why is the sky blue?").await?;
    let mut stream = session.generate_stream(GenerationConfig::default()).await?;
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk?);
    }
    drop(stream);
    assert!(chunks.len() > 1, "expected several deltas, got {chunks:?}");
    assert!(!chunks.concat().trim().is_empty());

    // The session is usable again after a stream is dropped early.
    session.add_query_chunk("Say it again, longer.").await?;
    let mut stream = session.generate_stream(GenerationConfig::default()).await?;
    assert!(stream.next().await.is_some());
    drop(stream);
    session.add_query_chunk("Reply with: ok").await?;
    let mut retries = 0;
    loop {
        match session.generate(GenerationConfig::default()).await {
            Ok(response) => {
                assert!(!response.text.is_empty());
                break;
            }
            // The cancelled request can still be winding down in Swift.
            Err(error) if retries < 20 => {
                retries += 1;
                eprintln!("retrying after: {error}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                session.add_query_chunk("Reply with: ok").await?;
            }
            Err(error) => return Err(error),
        }
    }
    session.close().await
}

async fn assert_variant_prompt(
    expected: rust_local_ai::AppleModelVariant,
) -> rust_local_ai::Result<()> {
    use rust_local_ai::ModelMetadataSource;

    let model = detect().await?;
    let availability = model.availability().await;
    assert!(availability.available, "{availability:?}");
    let metadata = model.model_metadata().await.expect("Apple model metadata");
    assert_eq!(metadata.variant, expected);
    assert_eq!(metadata.source, Some(ModelMetadataSource::Runtime));
    assert!(!metadata.display_name.trim().is_empty());
    let session = model.open_session(None).await?;
    session
        .add_query_chunk("Reply with exactly the word blue, in lowercase and without punctuation.")
        .await?;
    let output = session.generate(GenerationConfig::default()).await?;
    assert_eq!(output.text.trim(), "blue");
    session.close().await
}

#[tokio::test]
#[ignore = "requires macOS 27 hardware reporting AFM 3 Core"]
async fn apple_afm_core3_prompt_regression() -> rust_local_ai::Result<()> {
    assert_variant_prompt(rust_local_ai::AppleModelVariant::Core3).await
}

#[tokio::test]
#[ignore = "requires macOS 27 hardware reporting AFM 3 Core Advanced"]
async fn apple_afm_core_advanced3_prompt_regression() -> rust_local_ai::Result<()> {
    assert_variant_prompt(rust_local_ai::AppleModelVariant::CoreAdvanced3).await
}
