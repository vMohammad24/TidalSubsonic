use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(Default)]
pub enum Quality {
	Low,
	High,
	Lossless,
	#[default]
	HiRes,
}

impl Quality {
	pub fn as_api_str(self) -> &'static str {
		match self {
			Self::Low => "LOW",
			Self::High => "HIGH",
			Self::Lossless => "LOSSLESS",
			Self::HiRes => "HI_RES_LOSSLESS",
		}
	}
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(Default)]
pub enum VideoQuality {
	Low,
	Medium,
	#[default]
	High,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(Default)]
pub enum AudioMode {
	#[default]
	Stereo,
	Sony360,
	DolbyAtmos,
}
