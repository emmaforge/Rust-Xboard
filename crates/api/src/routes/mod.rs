pub mod admin;
pub mod client;
pub mod guest;
pub mod passport;
pub mod server;
pub mod user;

/// Multipart image for a new support ticket or a reply.
#[derive(utoipa::ToSchema)]
pub struct TicketImageUploadRequest {
    /// One PNG, JPEG, GIF or WebP image, at most 5 MiB before compression.
    #[schema(value_type = String, format = Binary)]
    pub file: Vec<u8>,
}
