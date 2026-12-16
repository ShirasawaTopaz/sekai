//! 图片生成客户端（OpenAI 兼容 Images API）。
//!
//! 请求 `POST {base_url}/images/generations`，body 为 `{model, prompt, n:1, size?}`；
//! 响应支持 `data[0].b64_json` 或 `data[0].url`（下载时不带 API key）。
//! 生成结果只保留在内存（字节 + 格式），不落盘；大小与格式同飞书消息图片约束：
//! ≤10 MiB、PNG/JPEG/WEBP/GIF/BMP。零新增依赖（base64 由 crate::sha1 提供）。

use std::sync::Mutex;
use std::time::Duration;

use crate::config::{ImageConfig, valid_image_size};
use crate::http::{HttpClient, HttpError, HttpRequest, HttpResponse, StdHttpClient};
use crate::json::Json;
use crate::sha1::base64_decode;

/// 单张图片最大字节数（飞书消息图片上限 10 MiB）。
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// 图像生成请求超时（文生图通常需要数十秒）。
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// prompt 最大字符数（与工具 schema 的 maxLength 一致）。
pub const MAX_PROMPT_CHARS: usize = 2000;

/// 支持的图片格式（由魔数嗅探确定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// PNG。
    Png,
    /// JPEG。
    Jpeg,
    /// WEBP。
    Webp,
    /// GIF（静态）。
    Gif,
    /// BMP。
    Bmp,
}

impl ImageFormat {
    /// MIME 类型。
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
            Self::Bmp => "image/bmp",
        }
    }

    /// 文件扩展名（不含点）。
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
            Self::Gif => "gif",
            Self::Bmp => "bmp",
        }
    }
}

/// 生成成功的图片（内存字节 + 嗅探格式）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedImage {
    /// 图片原始字节。
    pub bytes: Vec<u8>,
    /// 图片格式。
    pub format: ImageFormat,
}

impl GeneratedImage {
    /// MIME 类型。
    pub fn mime(&self) -> &'static str {
        self.format.mime()
    }

    /// 上传用文件名。
    pub fn filename(&self) -> String {
        format!("image.{}", self.format.extension())
    }
}

/// 按文件魔数识别图片格式；不支持/空数据返回 None。
pub fn sniff_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else {
        None
    }
}

/// 图像生成器抽象（测试可注入替身）。
pub trait ImageGenerator: Send + Sync {
    /// 按提示词生成图片；失败返回脱敏后的错误消息。
    fn generate(&self, prompt: &str, size: Option<&str>) -> Result<GeneratedImage, String>;
}

/// OpenAI 兼容 Images API 客户端。
pub struct ImageClient {
    http: Mutex<Box<dyn HttpClient>>,
    config: ImageConfig,
    timeout: Duration,
}

impl ImageClient {
    /// 用配置构造客户端；实际请求在 [`ImageGenerator::generate`] 时才发起。
    pub fn new(config: ImageConfig) -> Self {
        Self {
            http: Mutex::new(Box::new(StdHttpClient::new())),
            config,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        }
    }

    #[cfg(test)]
    fn with_http(config: ImageConfig, http: Box<dyn HttpClient>) -> Self {
        Self {
            http: Mutex::new(http),
            config,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        }
    }

    /// images/generations 端点 URL。
    pub fn images_url(&self) -> String {
        format!(
            "{}/images/generations",
            self.config.base_url.trim_end_matches('/')
        )
    }

    fn sanitize(&self, message: &str) -> String {
        let mut text = if self.config.api_key.is_empty() {
            message.to_string()
        } else {
            message.replace(&self.config.api_key, "<redacted>")
        };
        if text.chars().count() > 200 {
            text = text.chars().take(200).collect();
        }
        text
    }

    fn error_from_response(&self, status: u16, text: &str) -> String {
        let detail = Json::parse(text).ok().and_then(|value| {
            let message = value
                .get_path(&["error", "message"])
                .and_then(Json::as_str)
                .or_else(|| value.get("message").and_then(Json::as_str))
                .or_else(|| value.get("msg").and_then(Json::as_str))
                .map(str::trim)
                .filter(|message| !message.is_empty())?;
            Some(self.sanitize(message))
        });
        match detail {
            Some(message) => format!("HTTP {status}：{message}"),
            None => format!("HTTP {status}"),
        }
    }

    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        let mut http = self.http.lock().unwrap_or_else(|p| p.into_inner());
        http.execute(request).map_err(|error| match error {
            HttpError::Timeout => String::from("图片生成请求超时"),
            _ => String::from("图片生成请求连接或读写失败"),
        })
    }

    fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(String::from("生成图片的 URL 非法"));
        }
        // 不对第三方图片 URL 发送 Authorization，避免泄漏 API key。
        let request = HttpRequest::new("GET", url).timeout(self.timeout);
        let response = self.execute(&request)?;
        if !(200..300).contains(&response.status) {
            return Err(format!("下载生成图片失败：HTTP {}", response.status));
        }
        if response.body.len() > MAX_IMAGE_BYTES {
            return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节上限"));
        }
        Ok(response.body)
    }
}

impl ImageGenerator for ImageClient {
    fn generate(&self, prompt: &str, size: Option<&str>) -> Result<GeneratedImage, String> {
        let size = size.filter(|value| !value.is_empty());
        if let Some(size) = size
            && !valid_image_size(size)
        {
            return Err(String::from("size 必须为 WIDTHxHEIGHT（每边 64..=4096）"));
        }
        let mut body = Json::object(vec![
            ("model", Json::string(self.config.model.clone())),
            ("prompt", Json::string(prompt)),
            ("n", Json::num(1)),
        ]);
        if let Some(size) = size.or(self.config.size.as_deref()) {
            body.set("size", Json::string(size));
        }
        let request = HttpRequest::new("POST", self.images_url())
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json_body(&body)
            .timeout(self.timeout);
        let response = self.execute(&request)?;
        let text = String::from_utf8_lossy(&response.body);
        if !(200..300).contains(&response.status) {
            return Err(self.error_from_response(response.status, &text));
        }
        let value = Json::parse(&text).map_err(|_| String::from("图片生成响应不是合法 JSON"))?;
        let data = value
            .get("data")
            .and_then(Json::as_array)
            .ok_or_else(|| String::from("图片生成响应缺少 data 数组"))?;
        let first = data
            .first()
            .ok_or_else(|| String::from("图片生成响应 data 为空"))?;
        let bytes = if let Some(encoded) = first.get("b64_json").and_then(Json::as_str) {
            // 解码前按 base64 长度估算上限，避免异常响应撑大内存。
            let max_encoded = (MAX_IMAGE_BYTES.div_ceil(3) * 4) + 64;
            if encoded.len() > max_encoded {
                return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节上限"));
            }
            base64_decode(encoded).map_err(|error| format!("图片 base64 解码失败：{error}"))?
        } else if let Some(url) = first.get("url").and_then(Json::as_str) {
            self.download(url)?
        } else {
            return Err(String::from("图片生成响应缺少 b64_json 或 url"));
        };
        if bytes.is_empty() {
            return Err(String::from("生成的图片为空"));
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(format!("图片超过 {MAX_IMAGE_BYTES} 字节上限"));
        }
        let format = sniff_format(&bytes).ok_or_else(|| {
            String::from("生成的图片格式不受支持（仅支持 PNG/JPEG/WEBP/GIF/BMP）")
        })?;
        Ok(GeneratedImage { bytes, format })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha1::base64_encode;
    use std::collections::VecDeque;
    use std::sync::Arc;

    const PNG_SAMPLE: &[u8] = b"\x89PNG\r\n\x1a\nsekai-test-image";
    const SECRET: &str = "sk-image-secret";

    struct MockHttp {
        responses: VecDeque<Result<HttpResponse, HttpError>>,
        requests: Arc<Mutex<Vec<HttpRequest>>>,
    }

    impl HttpClient for MockHttp {
        fn execute(&mut self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .pop_front()
                .unwrap_or_else(|| Err(HttpError::Io(String::from("no mock response"))))
        }
    }

    fn config(size: Option<&str>) -> ImageConfig {
        ImageConfig {
            base_url: String::from("https://img.example/v1"),
            api_key: String::from(SECRET),
            model: String::from("img-model"),
            size: size.map(String::from),
        }
    }

    fn ok_json(body: String) -> Result<HttpResponse, HttpError> {
        Ok(HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: body.into_bytes(),
        })
    }

    fn make_client(
        config: ImageConfig,
        responses: Vec<Result<HttpResponse, HttpError>>,
    ) -> (ImageClient, Arc<Mutex<Vec<HttpRequest>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let http = MockHttp {
            responses: responses.into(),
            requests: Arc::clone(&requests),
        };
        (ImageClient::with_http(config, Box::new(http)), requests)
    }

    #[test]
    fn b64_json_success_sends_expected_request() {
        let encoded = base64_encode(PNG_SAMPLE);
        let body = Json::object(vec![(
            "data",
            Json::Array(vec![Json::object(vec![(
                "b64_json",
                Json::string(encoded),
            )])]),
        )])
        .to_compact_string();
        let (client, requests) = make_client(config(None), vec![ok_json(body)]);
        let image = client.generate("a red cat", Some("1024x1024")).unwrap();
        assert_eq!(image.bytes, PNG_SAMPLE);
        assert_eq!(image.format, ImageFormat::Png);
        assert_eq!(image.mime(), "image/png");
        assert_eq!(image.filename(), "image.png");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "https://img.example/v1/images/generations");
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "Authorization" && value == "Bearer sk-image-secret")
        );
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "Content-Type" && value == "application/json")
        );
        let sent = Json::parse(std::str::from_utf8(&request.body).unwrap()).unwrap();
        assert_eq!(sent.get("model").and_then(Json::as_str), Some("img-model"));
        assert_eq!(sent.get("prompt").and_then(Json::as_str), Some("a red cat"));
        assert_eq!(sent.get("n").and_then(Json::as_i64), Some(1));
        assert_eq!(sent.get("size").and_then(Json::as_str), Some("1024x1024"));
    }

    #[test]
    fn url_response_downloads_without_authorization_and_uses_configured_size() {
        let body = Json::object(vec![(
            "data",
            Json::Array(vec![Json::object(vec![(
                "url",
                Json::string("https://cdn.example/img.png"),
            )])]),
        )])
        .to_compact_string();
        let download = Ok(HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: PNG_SAMPLE.to_vec(),
        });
        let (client, requests) =
            make_client(config(Some("1536x1024")), vec![ok_json(body), download]);
        let image = client.generate("a cat", None).unwrap();
        assert_eq!(image.bytes, PNG_SAMPLE);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let sent = Json::parse(std::str::from_utf8(&requests[0].body).unwrap()).unwrap();
        assert_eq!(sent.get("size").and_then(Json::as_str), Some("1536x1024"));
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].url, "https://cdn.example/img.png");
        assert!(
            requests[1]
                .headers
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("Authorization"))
        );
    }

    #[test]
    fn invalid_size_is_rejected_before_http() {
        let (client, requests) = make_client(config(None), Vec::new());
        assert!(client.generate("cat", Some("10x10")).is_err());
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn errors_are_classified_and_api_key_redacted() {
        let (client, _) = make_client(
            config(None),
            vec![Ok(HttpResponse {
                status: 401,
                headers: Vec::new(),
                body: format!(r#"{{"error":{{"message":"bad key {SECRET} rejected"}}}}"#)
                    .into_bytes(),
            })],
        );
        let error = client.generate("cat", None).unwrap_err();
        assert!(error.contains("HTTP 401"), "{error}");
        assert!(error.contains("<redacted>"), "{error}");
        assert!(!error.contains(SECRET), "{error}");

        let (client, _) = make_client(config(None), vec![Err(HttpError::Timeout)]);
        assert!(client.generate("cat", None).unwrap_err().contains("超时"));
    }

    #[test]
    fn response_validation_rejects_missing_or_unsupported_images() {
        let (client, _) = make_client(config(None), vec![ok_json(String::from("{\"data\":[]}"))]);
        assert!(
            client
                .generate("cat", None)
                .unwrap_err()
                .contains("data 为空")
        );
        let body = Json::object(vec![(
            "data",
            Json::Array(vec![Json::object(vec![(
                "b64_json",
                Json::string(base64_encode(b"not an image")),
            )])]),
        )])
        .to_compact_string();
        let (client, _) = make_client(config(None), vec![ok_json(body)]);
        assert!(
            client
                .generate("cat", None)
                .unwrap_err()
                .contains("格式不受支持")
        );
        // 超过解码上限的 b64_json 在解码前就拒绝。
        let huge = "A".repeat(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 128);
        let body = Json::object(vec![(
            "data",
            Json::Array(vec![Json::object(vec![("b64_json", Json::string(huge))])]),
        )])
        .to_compact_string();
        let (client, _) = make_client(config(None), vec![ok_json(body)]);
        assert!(client.generate("cat", None).unwrap_err().contains("上限"));
    }

    #[test]
    fn sniff_format_recognizes_supported_headers() {
        assert_eq!(
            sniff_format(b"\x89PNG\r\n\x1a\nrest"),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            sniff_format(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(sniff_format(b"RIFF1234WEBPrest"), Some(ImageFormat::Webp));
        assert_eq!(sniff_format(b"GIF89arest"), Some(ImageFormat::Gif));
        assert_eq!(sniff_format(b"BMrest"), Some(ImageFormat::Bmp));
        assert_eq!(sniff_format(b""), None);
        assert_eq!(sniff_format(b"SVG"), None);
    }
}
