//! Category inference with a GitHub Copilot decision model.
//!
//! Decision models answer narrowly defined questions with normalized
//! probabilities instead of free text. They are experimental in the Copilot
//! SDK and CLI, and may not be enabled for every account, so whenever the
//! decision model can't confidently answer, Formanator visibly falls back to
//! a regular Copilot CLI session on the same client.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};
use copilot_sdk::Client as CopilotClient;
use copilot_sdk::rpc::{
    DecisionAnswer, DecisionContext, DecisionContextText, DecisionOption, DecisionQuestion,
    DecisionQuestionChoice, DecisionsAskRequest, DecisionsAskResult,
};

use crate::category_inference::{CategoryInferenceSource, InferredCategoryAndBenefit};
use crate::forma::BenefitWithCategories;
use crate::llm;
use crate::verbose::is_enabled as is_verbose;

const QUESTION_NAME: &str = "category";
const NO_MATCH: &str = "no_match";
const PURPOSE: &str = "formanator.category";
const MIN_PROBABILITY: f64 = 0.5;
// The runtime's default deadline is 5 seconds, which is tight once the
// request includes credential resolution and a long list of categories.
const TIMEOUT_MS: i32 = 15_000;

#[derive(Debug)]
struct CategoryOption {
    benefit: String,
    category: String,
}

/// Infer the benefit and category using GitHub Copilot's default decision
/// model, falling back to a Copilot CLI session when it can't answer
/// confidently.
pub fn infer_category_and_benefit(
    merchant: &str,
    description: &str,
    benefits_with_categories: &[BenefitWithCategories],
    copilot_cli_path: Option<&Path>,
) -> Result<InferredCategoryAndBenefit> {
    let (request, options) = build_request(merchant, description, benefits_with_categories)?;

    llm::run_blocking(async {
        let client = llm::start_copilot_client(copilot_cli_path).await?;
        let result = infer_with_client(
            &client,
            request,
            &options,
            merchant,
            description,
            benefits_with_categories,
        )
        .await;
        let _ = client.stop().await;
        result
    })
}

async fn infer_with_client(
    client: &CopilotClient,
    request: DecisionsAskRequest,
    options: &BTreeMap<String, CategoryOption>,
    merchant: &str,
    description: &str,
    benefits_with_categories: &[BenefitWithCategories],
) -> Result<InferredCategoryAndBenefit> {
    if is_verbose() {
        match serde_json::to_string(&request) {
            Ok(body) => eprintln!("[verbose] > GitHub Copilot decisions.ask: {body}"),
            Err(error) => {
                eprintln!(
                    "[verbose] > GitHub Copilot decisions.ask: <failed to serialize: {error}>"
                )
            }
        }
    }

    let fallback_reason = match client.rpc().decisions().ask(request).await {
        Ok(result) => {
            if is_verbose() {
                match serde_json::to_string(&result) {
                    Ok(body) => eprintln!("[verbose] < GitHub Copilot decision: {body}"),
                    Err(error) => {
                        eprintln!(
                            "[verbose] < GitHub Copilot decision: <failed to serialize: {error}>"
                        )
                    }
                }
            }
            match interpret_result(&result, options) {
                Ok(inferred) => return Ok(inferred),
                Err(reason) => reason,
            }
        }
        Err(error) => describe_error(&error),
    };

    eprintln!(
        "GitHub Copilot's decision model {fallback_reason}; falling back to the GitHub Copilot CLI."
    );

    let prompt = llm::category_prompt(merchant, description, benefits_with_categories);
    let response = llm::copilot_run_session(client, prompt, None).await?;
    llm::match_inferred_category(
        &response,
        benefits_with_categories,
        CategoryInferenceSource::CopilotCli,
    )
}

fn build_request(
    merchant: &str,
    description: &str,
    benefits_with_categories: &[BenefitWithCategories],
) -> Result<(DecisionsAskRequest, BTreeMap<String, CategoryOption>)> {
    // Forma often offers the same category under several benefits. Offering
    // one option per benefit and category would split the probability across
    // near-identical options, so offer each category once and, like
    // `llm::match_inferred_category`, claim it against the first benefit
    // that offers it.
    let mut categories: Vec<(String, Vec<&str>)> = Vec::new();
    for benefit in benefits_with_categories {
        for category in &benefit.categories {
            let category_name = category
                .subcategory_alias
                .as_deref()
                .unwrap_or(&category.subcategory_name);
            let benefit_name = benefit.benefit.name.as_str();
            match categories
                .iter_mut()
                .find(|(name, _)| name == category_name)
            {
                Some((_, benefits)) if !benefits.contains(&benefit_name) => {
                    benefits.push(benefit_name)
                }
                Some(_) => {}
                None => categories.push((category_name.to_string(), vec![benefit_name])),
            }
        }
    }

    if categories.is_empty() {
        bail!("Forma returned no categories to choose from.");
    }

    let mut options = BTreeMap::new();
    let mut decision_options = Vec::new();
    for (index, (category, benefits)) in categories.into_iter().enumerate() {
        let value = format!("category_{index}");
        decision_options.push(DecisionOption {
            value: value.clone(),
            description: Some(format!(
                "Category: {category}; offered under: {}",
                benefits.join(", ")
            )),
        });
        options.insert(
            value,
            CategoryOption {
                benefit: benefits[0].to_string(),
                category,
            },
        );
    }

    decision_options.push(DecisionOption {
        value: NO_MATCH.to_string(),
        description: Some(
            "None of the listed categories appropriately describes the purchase.".to_string(),
        ),
    });

    let request = DecisionsAskRequest {
        context: DecisionContext::Text(DecisionContextText {
            text: format!("Merchant: {merchant}\nDescription: {description}"),
            ..Default::default()
        }),
        git_hub_token: None,
        model: None,
        purpose: Some(PURPOSE.to_string()),
        questions: vec![DecisionQuestion::Choice(DecisionQuestionChoice {
            name: QUESTION_NAME.to_string(),
            instructions: "Which Forma category best describes this expense claim?".to_string(),
            options: decision_options,
            ..Default::default()
        })],
        selection_id: None,
        timeout_ms: Some(TIMEOUT_MS),
    };

    Ok((request, options))
}

/// Map a decision to a benefit and category, or explain why it can't be
/// trusted so the caller can fall back to the LLM.
fn interpret_result(
    result: &DecisionsAskResult,
    options: &BTreeMap<String, CategoryOption>,
) -> std::result::Result<InferredCategoryAndBenefit, String> {
    let answer = result
        .answers
        .iter()
        .find(|answer| answer_name(answer) == QUESTION_NAME)
        .ok_or_else(|| "did not answer the category question".to_string())?;

    let choice = match answer {
        DecisionAnswer::Choice(choice) => choice,
        DecisionAnswer::Refused(_) => return Err("declined to choose a category".to_string()),
        DecisionAnswer::Boolean(_) | DecisionAnswer::Score(_) => {
            return Err("returned an unexpected answer type".to_string());
        }
    };

    if choice.value == NO_MATCH {
        return Err("found no matching category".to_string());
    }
    if choice.tied {
        return Err("was split between multiple categories".to_string());
    }

    // The SDK's `confidence` measures how peaked the distribution is, not the
    // probability of being right, so use the chosen option's probability.
    let probability = choice
        .probabilities
        .iter()
        .find(|option| option.value == choice.value)
        .map_or(0.0, |option| option.probability);
    if probability < MIN_PROBABILITY {
        return Err(format!(
            "was uncertain about the category (probability {probability:.2})"
        ));
    }

    let selected = options
        .get(&choice.value)
        .ok_or_else(|| format!("selected an unknown category option ({})", choice.value))?;

    Ok(InferredCategoryAndBenefit {
        category: selected.category.clone(),
        benefit: selected.benefit.clone(),
        source: CategoryInferenceSource::CopilotDecision,
    })
}

fn answer_name(answer: &DecisionAnswer) -> &str {
    match answer {
        DecisionAnswer::Boolean(answer) => &answer.name,
        DecisionAnswer::Choice(answer) => &answer.name,
        DecisionAnswer::Score(answer) => &answer.name,
        DecisionAnswer::Refused(answer) => &answer.name,
    }
}

/// Describe a failed `decisions.ask` call. Decision errors carry a `kind`
/// such as `notEnabled` or `rateLimited` in their JSON-RPC error data.
fn describe_error(error: &copilot_sdk::Error) -> String {
    describe_error_data(error.rpc_data()).unwrap_or_else(|| format!("returned an error ({error})"))
}

/// Describe decision error data, including any request violations, such as
/// a question with more options than the model accepts.
fn describe_error_data(data: Option<&serde_json::Value>) -> Option<String> {
    let data = data?;
    let kind = data.get("kind")?.as_str()?;
    let violations: Vec<String> = data
        .get("violations")
        .and_then(|violations| violations.as_array())
        .into_iter()
        .flatten()
        .filter_map(|violation| {
            let path = violation.get("path")?.as_str()?;
            let rule = violation.get("rule")?.as_str()?;
            let actual = violation.get("actual").and_then(|value| value.as_i64());
            let limit = violation.get("limit").and_then(|value| value.as_i64());
            Some(match (actual, limit) {
                (Some(actual), Some(limit)) => format!("{path} {rule} is {actual}, limit {limit}"),
                _ => format!("{path} {rule}"),
            })
        })
        .collect();

    Some(if violations.is_empty() {
        format!("returned an error ({kind})")
    } else {
        format!("returned an error ({kind}: {})", violations.join("; "))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::forma::{Benefit, Category};

    fn benefits() -> Vec<BenefitWithCategories> {
        let benefit = |name: &str, categories: &[(&str, Option<&str>)]| BenefitWithCategories {
            benefit: Benefit {
                id: format!("{name}-id"),
                name: name.to_string(),
                remaining_amount: 100.0,
                remaining_amount_currency: "GBP".to_string(),
            },
            categories: categories
                .iter()
                .map(|(subcategory, alias)| Category {
                    category_id: "category-id".to_string(),
                    category_name: "Category".to_string(),
                    subcategory_name: subcategory.to_string(),
                    subcategory_value: subcategory.to_string(),
                    subcategory_alias: alias.map(ToString::to_string),
                    benefit_id: format!("{name}-id"),
                })
                .collect(),
        };
        vec![
            benefit("Wellness", &[("gym", None), ("apps", Some("Fitness apps"))]),
            benefit(
                "Learning",
                &[("books", Some("Books")), ("apps", Some("Fitness apps"))],
            ),
        ]
    }

    fn choice_result(value: &str, probabilities: &[(&str, f64)], tied: bool) -> DecisionsAskResult {
        serde_json::from_value(json!({
            "answers": [{
                "kind": "choice",
                "name": QUESTION_NAME,
                "value": value,
                "confidence": 0.5,
                "tied": tied,
                "probabilities": probabilities
                    .iter()
                    .map(|(value, probability)| json!({ "value": value, "probability": probability }))
                    .collect::<Vec<_>>(),
            }],
            "latencyMs": 120,
            "model": "decision-model",
        }))
        .expect("valid decision result")
    }

    #[test]
    fn request_offers_each_category_once_and_a_no_match_option() {
        let (request, options) = build_request("Peloton", "App subscription", &benefits()).unwrap();

        let body = serde_json::to_value(&request).unwrap();
        assert_eq!(
            body["context"],
            json!({ "kind": "text", "text": "Merchant: Peloton\nDescription: App subscription" })
        );
        assert_eq!(body["purpose"], PURPOSE);
        assert_eq!(body["timeoutMs"], TIMEOUT_MS);
        assert!(body.get("model").is_none());
        let question = &body["questions"][0];
        assert_eq!(question["kind"], "choice");
        assert_eq!(question["name"], QUESTION_NAME);
        assert_eq!(
            question["options"],
            json!([
                { "value": "category_0", "description": "Category: gym; offered under: Wellness" },
                {
                    "value": "category_1",
                    "description": "Category: Fitness apps; offered under: Wellness, Learning"
                },
                { "value": "category_2", "description": "Category: Books; offered under: Learning" },
                {
                    "value": NO_MATCH,
                    "description": "None of the listed categories appropriately describes the purchase."
                },
            ])
        );
        assert_eq!(options.len(), 3);
    }

    #[test]
    fn request_requires_at_least_one_category() {
        let error = build_request("m", "d", &[]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Forma returned no categories to choose from."
        );
    }

    #[test]
    fn confident_choice_maps_back_to_the_benefit_and_category() {
        let (_, options) = build_request("m", "d", &benefits()).unwrap();
        let result = choice_result(
            "category_1",
            &[("category_2", 0.1), ("category_1", 0.8), (NO_MATCH, 0.1)],
            false,
        );

        let inferred = interpret_result(&result, &options).unwrap();

        assert_eq!(inferred.benefit, "Wellness");
        assert_eq!(inferred.category, "Fitness apps");
        assert_eq!(inferred.source, CategoryInferenceSource::CopilotDecision);
    }

    #[test]
    fn untrustworthy_answers_explain_why_they_fall_back() {
        let (_, options) = build_request("m", "d", &benefits()).unwrap();
        let cases = [
            (
                choice_result(
                    "category_2",
                    &[("category_2", 0.4), ("category_0", 0.35)],
                    false,
                ),
                "was uncertain about the category (probability 0.40)",
            ),
            (
                choice_result(NO_MATCH, &[(NO_MATCH, 0.9)], false),
                "found no matching category",
            ),
            (
                choice_result(
                    "category_2",
                    &[("category_2", 0.5), ("category_0", 0.5)],
                    true,
                ),
                "was split between multiple categories",
            ),
            (
                choice_result("category_9", &[("category_9", 0.9)], false),
                "selected an unknown category option (category_9)",
            ),
        ];

        for (result, expected) in cases {
            assert_eq!(interpret_result(&result, &options).unwrap_err(), expected);
        }
    }

    #[test]
    fn error_descriptions_include_request_violations() {
        let invalid = json!({
            "kind": "invalidRequest",
            "violations": [
                { "path": "questions[0].options", "rule": "maxOptions", "actual": 117, "limit": 10 }
            ]
        });
        assert_eq!(
            describe_error_data(Some(&invalid)).unwrap(),
            "returned an error (invalidRequest: questions[0].options maxOptions is 117, limit 10)"
        );
        assert_eq!(
            describe_error_data(Some(&json!({ "kind": "unavailable" }))).unwrap(),
            "returned an error (unavailable)"
        );
        assert!(describe_error_data(None).is_none());
    }

    #[test]
    fn refused_answers_fall_back() {
        let (_, options) = build_request("m", "d", &benefits()).unwrap();
        let result: DecisionsAskResult = serde_json::from_value(json!({
            "answers": [{ "kind": "refused", "name": QUESTION_NAME }],
            "latencyMs": 120,
            "model": "decision-model",
        }))
        .unwrap();

        assert_eq!(
            interpret_result(&result, &options).unwrap_err(),
            "declined to choose a category"
        );
    }

    /// Run `infer_with_client` against a scripted runtime that answers each
    /// request in turn with `responses`, returning the inference result and
    /// the methods the runtime received.
    fn infer_with_scripted_runtime(
        responses: Vec<serde_json::Value>,
    ) -> (Result<InferredCategoryAndBenefit>, Vec<String>) {
        use copilot_sdk::ClientMode;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (transport, peer) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(transport);
            let client = CopilotClient::from_streams(
                ClientMode::CodingAgent,
                reader,
                writer,
                std::env::current_dir().unwrap(),
            )
            .unwrap();

            let fixture = tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(peer);
                let mut reader = BufReader::new(reader);
                let mut methods = Vec::new();
                for response in responses {
                    let mut header = String::new();
                    reader.read_line(&mut header).await.unwrap();
                    let length: usize = header
                        .trim()
                        .strip_prefix("Content-Length: ")
                        .unwrap()
                        .parse()
                        .unwrap();
                    reader.read_line(&mut String::new()).await.unwrap();
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).await.unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    methods.push(request["method"].as_str().unwrap().to_string());

                    let mut message = response;
                    message["jsonrpc"] = json!("2.0");
                    message["id"] = request["id"].clone();
                    let message = message.to_string();
                    writer
                        .write_all(
                            format!("Content-Length: {}\r\n\r\n{message}", message.len())
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                }
                (methods, reader, writer)
            });

            let benefits = benefits();
            let (request, options) =
                build_request("Peloton", "App subscription", &benefits).unwrap();
            let result = infer_with_client(
                &client,
                request,
                &options,
                "Peloton",
                "App subscription",
                &benefits,
            )
            .await;
            let (methods, _reader, _writer) = fixture.await.unwrap();
            (result, methods)
        })
    }

    #[test]
    fn confident_decision_is_used_without_an_llm_session() {
        let (result, methods) = infer_with_scripted_runtime(vec![json!({
            "result": {
                "answers": [{
                    "kind": "choice",
                    "name": QUESTION_NAME,
                    "value": "category_1",
                    "confidence": 0.85,
                    "tied": false,
                    "probabilities": [
                        { "value": "category_2", "probability": 0.05 },
                        { "value": "category_0", "probability": 0.05 },
                        { "value": "category_1", "probability": 0.85 },
                        { "value": NO_MATCH, "probability": 0.05 },
                    ],
                }],
                "latencyMs": 120,
                "model": "decision-model",
            }
        })]);

        let inferred = result.expect("confident decision should be used");
        assert_eq!(inferred.benefit, "Wellness");
        assert_eq!(inferred.category, "Fitness apps");
        assert_eq!(inferred.source, CategoryInferenceSource::CopilotDecision);
        assert_eq!(methods, ["decisions.ask"]);
    }

    #[test]
    fn decision_errors_fall_back_to_a_session_on_the_same_client() {
        let (result, methods) = infer_with_scripted_runtime(vec![
            json!({
                "error": {
                    "code": -32603,
                    "message": "The decisions feature is disabled.",
                    "data": { "kind": "notEnabled" },
                }
            }),
            json!({ "error": { "code": -32603, "message": "session unavailable" } }),
        ]);

        let error = result.expect_err("the scripted session fails");
        assert!(
            format!("{error:#}").contains("Failed to create a GitHub Copilot session"),
            "{error:#}"
        );
        assert!(llm::is_provider_error(&error));
        assert_eq!(methods, ["decisions.ask", "session.create"]);
    }
}
