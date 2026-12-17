//! The model-independent image estimate must also bound supported tile-based OpenAI models.

use fastbrowse_core::llm::image_tokens;

#[test]
fn test_image_tokens_bound_gpt_4o_mini_high_detail() {
    // OpenAI's Images and vision guide, "GPT-4o, GPT-4.1, GPT-4o-mini, CUA, and o-series":
    // gpt-4o-mini bills 2,833 base tokens plus 5,667 per 512px tile. A 1024px square
    // is resized to a 768px square, which still takes four tiles at high/auto detail.
    // https://developers.openai.com/api/docs/guides/images-vision#calculating-costs
    let billed = 2_833 + 4 * 5_667;
    assert!(
        image_tokens(1024, 1024) >= billed,
        "the context guard reserves {} tokens for an image that gpt-4o-mini bills at {billed}",
        image_tokens(1024, 1024)
    );
}
