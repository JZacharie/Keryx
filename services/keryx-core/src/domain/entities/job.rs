use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Job {
    pub id: Uuid,
    pub source_url: String,
    pub target_langs: Vec<String>,
    pub status: JobStatus,
    pub progress: f32,
    pub style_config: StyleConfig,
    pub assets_map: Vec<SlideAsset>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum JobStatus {
    Pending,
    Downloading,
    Analyzing,
    Transcribing,
    Translating,
    GeneratingVisuals,
    CloningVoice,
    Composing,
    Completed,
    Failed(String),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct StyleConfig {
    pub prompt: String,
    pub lora: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SlideAsset {
    pub slide_index: u32,
    pub original_frame: String,
    pub timestamp: f64,
    pub translations: HashMap<String, TranslationAsset>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TranslationAsset {
    pub text: String,
    pub styled_image: Option<String>,
    pub audio: Option<String>,
    pub duration: f64,
}

impl Job {
    /// Creates a new localization job in the `Pending` state.
    pub fn new(source_url: String, target_langs: Vec<String>, style_config: StyleConfig) -> Self {
        Self {
            id: Uuid::new_v4(),
            source_url,
            target_langs,
            status: JobStatus::Pending,
            progress: 0.0,
            style_config,
            assets_map: Vec::new(),
        }
    }

    /// Transitions the job to `next` if allowed by the pipeline state machine.
    pub fn transition_to(&mut self, next: JobStatus) -> Result<(), String> {
        if !self.status.can_transition_to(&next) {
            return Err(format!(
                "Invalid job transition from {:?} to {:?}",
                self.status, next
            ));
        }
        if let Some(progress) = next.default_progress() {
            self.progress = progress;
        }
        self.status = next;
        Ok(())
    }
}

impl JobStatus {
    /// Returns `true` when the job has reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed(_))
    }

    /// Returns `true` if transitioning from `self` to `next` is valid.
    pub fn can_transition_to(&self, next: &Self) -> bool {
        if self.is_terminal() {
            return false;
        }
        if matches!(next, Self::Failed(_)) {
            return true;
        }
        matches!(
            (self, next),
            (Self::Pending, Self::Downloading)
                | (Self::Downloading, Self::Analyzing)
                | (Self::Analyzing, Self::Transcribing)
                | (Self::Transcribing, Self::Translating)
                | (Self::Translating, Self::GeneratingVisuals)
                | (Self::GeneratingVisuals, Self::CloningVoice)
                | (Self::CloningVoice, Self::Composing)
                | (Self::Composing, Self::Completed)
        )
    }

    /// Returns the canonical progress percentage for non-error pipeline stages.
    pub fn default_progress(&self) -> Option<f32> {
        match self {
            Self::Pending => Some(0.0),
            Self::Downloading => Some(0.1),
            Self::Analyzing => Some(0.25),
            Self::Transcribing => Some(0.4),
            Self::Translating => Some(0.55),
            Self::GeneratingVisuals => Some(0.7),
            Self::CloningVoice => Some(0.85),
            Self::Composing => Some(0.95),
            Self::Completed => Some(1.0),
            Self::Failed(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_style() -> StyleConfig {
        StyleConfig {
            prompt: "high-tech ui, clean minimalist slides".to_string(),
            lora: Some("tech_presentation_v1".to_string()),
        }
    }

    #[test]
    fn new_job_starts_pending_with_zero_progress() {
        let job = Job::new(
            "https://youtube.com/watch?v=test".to_string(),
            vec!["fr".to_string(), "es".to_string()],
            sample_style(),
        );

        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.progress, 0.0);
        assert!(job.assets_map.is_empty());
        assert_eq!(job.target_langs, vec!["fr", "es"]);
    }

    #[test]
    fn valid_pipeline_transitions_advance_status_and_progress() {
        let mut job = Job::new(
            "https://youtube.com/watch?v=test".to_string(),
            vec!["fr".to_string()],
            sample_style(),
        );

        let stages = [
            JobStatus::Downloading,
            JobStatus::Analyzing,
            JobStatus::Transcribing,
            JobStatus::Translating,
            JobStatus::GeneratingVisuals,
            JobStatus::CloningVoice,
            JobStatus::Composing,
            JobStatus::Completed,
        ];

        let mut prev_progress = job.progress;
        for stage in stages {
            assert!(job.transition_to(stage.clone()).is_ok());
            assert_eq!(job.status, stage);
            assert!(job.progress > prev_progress);
            prev_progress = job.progress;
        }
        assert_eq!(job.progress, 1.0);
        assert!(job.status.is_terminal());
    }

    #[test]
    fn invalid_and_post_terminal_transitions_are_rejected() {
        let mut job = Job::new(
            "https://youtube.com/watch?v=test".to_string(),
            vec!["fr".to_string()],
            sample_style(),
        );

        // Cannot jump directly from Pending to Completed
        assert!(job.transition_to(JobStatus::Completed).is_err());
        assert_eq!(job.status, JobStatus::Pending);

        // Any active state can transition to Failed
        assert!(job
            .transition_to(JobStatus::Failed("network error".to_string()))
            .is_ok());
        assert!(job.status.is_terminal());

        // Cannot transition out of Failed
        assert!(job.transition_to(JobStatus::Downloading).is_err());
    }

    #[test]
    fn job_serialization_roundtrip_preserves_assets_map() {
        let mut translations = HashMap::new();
        translations.insert(
            "fr".to_string(),
            TranslationAsset {
                text: "Bienvenue dans cette présentation...".to_string(),
                styled_image: Some("s3://processed/fr_frame_0.png".to_string()),
                audio: Some("s3://processed/fr_audio_0.wav".to_string()),
                duration: 4.2,
            },
        );

        let mut job = Job::new(
            "https://youtube.com/watch?v=test".to_string(),
            vec!["fr".to_string()],
            sample_style(),
        );
        job.assets_map.push(SlideAsset {
            slide_index: 0,
            original_frame: "s3://raw/frame_0.png".to_string(),
            timestamp: 0.0,
            translations,
        });

        let json = serde_json::to_string(&job).expect("serialize job");
        let decoded: Job = serde_json::from_str(&json).expect("deserialize job");
        assert_eq!(decoded.id, job.id);
        assert_eq!(decoded.assets_map.len(), 1);
        assert_eq!(decoded.assets_map[0].translations["fr"].duration, 4.2);
    }
}
