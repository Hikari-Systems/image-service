pub mod category;
pub mod image;

use actix_web::web;

/// Routes a browser or CDN calls directly, so they sit outside the API-key check.
/// Registered before [`configure`]'s scope.
pub fn configure_public(cfg: &mut web::ServiceConfig) {
    image::configure_public(cfg);
}

/// Everything under `/api` that needs `X-Api-Key`, relative to that scope.
pub fn configure(cfg: &mut web::ServiceConfig) {
    image::configure(cfg);
    category::configure(cfg);
}
