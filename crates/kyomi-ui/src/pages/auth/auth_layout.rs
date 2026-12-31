// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared layout component for all auth pages (login, signup, recovery).
//!
//! Matches `apps/frontend/src/pages/Login.jsx` layout structure and CSS classes.
//! Left panel: dark background with Kyomi branding (desktop only).
//! Right panel: centered content slot with title, subtitle, footer.

use leptos::prelude::*;

/// Shared layout for all authentication pages.
///
/// Renders the two-panel auth layout from React Login.jsx:
/// - Left: dark branded panel (hidden on mobile, `lg:flex lg:w-1/2`)
/// - Right: centered content with mobile logo, title/subtitle, children slot, and footer
///
/// Title and subtitle are reactive (`Signal<String>`) so the login page can
/// toggle between "Welcome back" / "Create your account" without remounting.
#[component]
pub fn AuthLayout(
    /// Title text (e.g., "Welcome back" or "Create your account").
    #[prop(into)]
    title: Signal<String>,
    /// Subtitle text (e.g., "Sign in to your account to continue").
    #[prop(into)]
    subtitle: Signal<String>,
    /// Main content slot (form fields, buttons, etc.).
    children: Children,
) -> impl IntoView {
    view! {
        // Outer container — theme-aware, respects user's localStorage preference
        <div class="min-h-screen bg-background flex">

            // ── Left side — Full Kyomi logo on warm-stone panel ─────────────
            // Hidden below 1024px (lg breakpoint); form fills the whole
            // viewport on mobile and tablets. Decorative — `aria-hidden`.
            <div
                class="hidden lg:flex lg:w-1/2 relative overflow-hidden auth-brand-panel items-center justify-center"
                aria-hidden="true"
            >
                <img
                    src="/kyomi_full_logo_white.svg"
                    alt=""
                    class="h-48 xl:h-56 w-auto select-none"
                />

                // Bottom marginalia — "DATA INTELLIGENCE" / "EST · 2025".
                // Geist Mono 10px small caps, 0.18em tracking, 30% opacity.
                <div class="absolute bottom-10 left-12 right-12 z-10 flex items-center justify-between font-mono text-[10px] uppercase text-[color:rgba(245,243,239,0.30)]" style="letter-spacing:0.18em;">
                    <span>"DATA INTELLIGENCE"</span>
                    <span>"EST \u{00B7} 2025"</span>
                </div>
            </div>

            // ── Right side — Form content ───────────────────────────────────
            // React: className="w-full lg:w-1/2 flex items-center justify-center p-8"
            <div class="w-full lg:w-1/2 flex items-center justify-center p-8">
                // React: className="w-full max-w-md"
                <div class="w-full max-w-md">

                    // ── Mobile logo + title/subtitle ────────────────────────
                    // React: className="text-center mb-8"
                    <div class="text-center mb-8">
                        // Mobile logo — React: className="lg:hidden mb-6"
                        <div class="lg:hidden mb-6">
                            <img src="/kyomi_full_logo.svg" alt="Kyomi" class="h-12 mx-auto dark:hidden"/>
                            <img src="/kyomi_full_logo_white.svg" alt="Kyomi" class="h-12 mx-auto hidden dark:block"/>
                        </div>
                        // Title — page-level landmark, DESIGN.md: 2xl token = 30px = text-3xl, Instrument Serif
                        <h1 class="text-3xl font-display text-foreground mb-2">
                            {title}
                        </h1>
                        // Subtitle — editorial voice: Instrument Serif italic 18px.
                        // Literal #3D3835 per Phase 3 plan spec: pinned warm-stone
                        // tone that stays correct regardless of dark-mode theme
                        // state (the tokenised `--color-secondary-foreground`
                        // flips to cool slate in dark mode).
                        <p class="text-[18px] text-[color:#3D3835] italic font-display leading-tight mb-8">
                            {subtitle}
                        </p>
                    </div>

                    // ── Main content slot ────────────────────────────────────
                    {children()}

                    // ── Footer ───────────────────────────────────────────────
                    // React: className="mt-8 pt-6 border-t border-border space-y-3"
                    <div class="mt-8 pt-6 border-t border-border space-y-3">
                        // Flex row — no `space-x-*`; each link carries its own
                        // `py-3 px-2` padding so the hit area reaches the WCAG
                        // 2.5.5 AAA minimum of 44x44px without changing visible
                        // text size. `py-3` = 12px top + 12px bottom + ~20px
                        // line-height on `text-sm` = 44px total.
                        <div class="flex justify-center items-center text-sm text-muted-foreground">
                            <a
                                href="https://kyomi.ai/privacy"
                                target="_blank"
                                rel="noopener noreferrer"
                                class="inline-block py-3 px-2 hover:text-foreground transition-colors"
                            >
                                "Privacy"
                            </a>
                            <span aria-hidden="true">"·"</span>
                            <a
                                href="https://kyomi.ai/terms"
                                target="_blank"
                                rel="noopener noreferrer"
                                class="inline-block py-3 px-2 hover:text-foreground transition-colors"
                            >
                                "Terms"
                            </a>
                            <span aria-hidden="true">"·"</span>
                            <a
                                href="https://kyomi.ai"
                                target="_blank"
                                rel="noopener noreferrer"
                                class="inline-block py-3 px-2 hover:text-foreground transition-colors"
                            >
                                "About"
                            </a>
                            <span aria-hidden="true">"·"</span>
                            <a
                                href="https://status.kyomi.ai"
                                target="_blank"
                                rel="noopener noreferrer"
                                class="inline-block py-3 px-2 hover:text-foreground transition-colors"
                            >
                                "Status"
                            </a>
                        </div>
                        // React: className="text-xs text-muted-foreground text-center"
                        <p class="text-xs text-muted-foreground text-center">
                            "All trademarks are property of their respective owners."
                        </p>
                    </div>
                </div>
            </div>
        </div>
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    /// Render the shared auth layout with an inert child and return the footer
    /// link row's inner HTML.
    fn footer_links_row() -> String {
        let owner = Owner::new();
        owner.set();
        let title = Signal::derive(|| "Welcome back".to_string());
        let subtitle = Signal::derive(|| "Sign in to your account to continue".to_string());
        let html = view! {
            <AuthLayout title=title subtitle=subtitle>
                <div>"form"</div>
            </AuthLayout>
        }
        .to_html();
        let row_marker = "flex justify-center items-center text-sm text-muted-foreground";
        let row_start = html
            .find(row_marker)
            .expect("AuthLayout must render its footer link row");
        let after_open = &html[row_start + row_marker.len()..];
        let content_start = after_open
            .find('>')
            .expect("footer link row opening tag must close")
            + 1;
        let content = &after_open[content_start..];
        let content_end = content
            .find("</div>")
            .expect("footer link row must close");
        content[..content_end].to_string()
    }

    /// The visible text inside `html` with tags removed and whitespace
    /// collapsed, so decorative spans between links read as single tokens.
    fn visible_text(html: &str) -> String {
        let mut text = String::new();
        let mut in_tag = false;
        for ch in html.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => text.push(ch),
                _ => {}
            }
        }
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn link_targets(html: &str) -> Vec<(String, String)> {
        let mut links = Vec::new();
        let mut rest = html;
        while let Some(pos) = rest.find("<a ") {
            rest = &rest[pos + 3..];
            let end = rest.find("</a>").expect("link must close");
            let (attributes, label) = rest[..end]
                .split_once('>')
                .expect("link opening tag must close");
            let href = attributes
                .split_once("href=\"")
                .and_then(|(_, tail)| tail.split_once('"'))
                .map(|(href, _)| href.to_string())
                .expect("link must have an href");
            links.push((href, label.trim().to_string()));
            rest = &rest[end + 4..];
        }
        links
    }

    /// KYO-1075: the footer shows exactly Privacy · Terms · About, with no
    /// dead Status link (the public status page was switched off) and no
    /// separator left dangling after the last link.
    #[test]
    fn footer_shows_privacy_terms_and_about_with_no_status_link() {
        let row = footer_links_row();
        assert_eq!(
            link_targets(&row),
            vec![
                (
                    "https://kyomi.ai/privacy".to_string(),
                    "Privacy".to_string()
                ),
                ("https://kyomi.ai/terms".to_string(), "Terms".to_string()),
                ("https://kyomi.ai".to_string(), "About".to_string()),
            ],
            "footer links must be Privacy, Terms and About in that order; rendered row: {row}"
        );
        assert_eq!(
            visible_text(&row),
            "Privacy · Terms · About",
            "footer must show separators only between its three links; rendered row: {row}"
        );
    }
}
