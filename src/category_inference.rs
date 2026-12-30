//! Category and benefit inference with selectable providers.

use std::path::Path;

use anyhow::Result;

use crate::cli::CategoryProvider;
use crate::forma::BenefitWithCategories;
use crate::{copilot_decision, llm, typesafe};

const DEFAULT_JEV_MIN_CONFIDENCE: f64 = 0.5;

#[derive(Debug, Clone)]
pub struct InferredCategoryAndBenefit {
    pub category: String,
    pub benefit: String,
    pub source: CategoryInferenceSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryInferenceSource {
    OpenAi,
    OpenAiCompatible,
    CopilotCli,
    Jev,
    CopilotDecision,
}

impl CategoryInferenceSource {
    /// Name of the provider that inferred the category. Works both at the
    /// start of a sentence and in parentheses after an inferred value.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::OpenAiCompatible => "OpenAI-compatible API",
            Self::CopilotCli => "GitHub Copilot CLI",
            Self::Jev => "Jev",
            Self::CopilotDecision => "GitHub Copilot's decision model",
        }
    }
}

pub struct CategoryInferenceOptions<'a> {
    pub provider: CategoryProvider,
    pub typesafe_api_key: Option<&'a str>,
    pub openai_api_key: Option<&'a str>,
    pub openai_base_url: Option<&'a str>,
    pub openai_model: Option<&'a str>,
    pub copilot_cli_path: Option<&'a Path>,
}

pub fn infer_category_and_benefit(
    merchant: &str,
    description: &str,
    benefits_with_categories: &[BenefitWithCategories],
    options: &CategoryInferenceOptions<'_>,
) -> Result<InferredCategoryAndBenefit> {
    match options.provider {
        CategoryProvider::Jev => {
            let decision = typesafe::infer_category_and_benefit(
                merchant,
                description,
                benefits_with_categories,
                options.typesafe_api_key,
            )?;

            if let Some(inferred) = decision.inferred
                && decision.confidence >= DEFAULT_JEV_MIN_CONFIDENCE
            {
                return Ok(inferred);
            }

            eprintln!(
                "Jev was uncertain about the category (confidence {:.2}); falling back to LLM inference.",
                decision.confidence
            );
        }
        CategoryProvider::Auto if !llm::has_openai_api_key(options.openai_api_key) => {
            return copilot_decision::infer_category_and_benefit(
                merchant,
                description,
                benefits_with_categories,
                options.copilot_cli_path,
            );
        }
        CategoryProvider::Auto | CategoryProvider::Llm => {}
    }

    llm::infer_category_and_benefit(
        merchant,
        description,
        benefits_with_categories,
        options.openai_api_key,
        options.openai_base_url,
        options.openai_model,
        options.copilot_cli_path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inference_sources_have_user_facing_names() {
        assert_eq!(
            CategoryInferenceSource::CopilotCli.display_name(),
            "GitHub Copilot CLI"
        );
        assert_eq!(CategoryInferenceSource::Jev.display_name(), "Jev");
        assert_eq!(
            CategoryInferenceSource::CopilotDecision.display_name(),
            "GitHub Copilot's decision model"
        );
    }
}
