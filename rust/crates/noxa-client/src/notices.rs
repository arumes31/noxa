//! Licence texts that must come with the client. A release is a single file, so
//! they are in it: `noxa-client --licenses` prints them.

macro_rules! notices {
    ($($title:literal, $path:literal;)*) => {
        concat!($(
            "======================================================================\n",
            $title,
            "\n======================================================================\n\n",
            include_str!($path),
            "\n\n",
        )*)
    };
}

/// All third-party notices as plain text, each under its own heading.
pub const THIRD_PARTY_NOTICES: &str = notices! {
    "Font Sora", "../../noxa-ui/assets/fonts/Sora-LICENSE";
    "Font Outfit", "../../noxa-ui/assets/fonts/Outfit-LICENSE";
    "Font JetBrains Mono", "../../noxa-ui/assets/fonts/JetBrainsMono-LICENSE";
    "Fallback fonts", "../assets/notices/epaint-fonts.txt";
    "Sounds and spoken announcements", "../../../../client/frontend/public/noxa-audio-licenses.txt";
    "libopus (opus.dll)", "../../../../client/internal/nativecapture/libopus/COPYING-libopus";
    "sonora (audio processing, from WebRTC)", "../assets/notices/sonora.txt";
    "WebView2 loader (YouTube player)", "../assets/notices/webview2-sdk.txt";
    "VP8 video codec", "../../noxa-client-video/assets/VP8-NOTICES.txt";
    "MediaPipe Selfie Segmenter model, Copyright Google LLC", "../../noxa-client-video/assets/selfie_segmenter-LICENSE.txt";
};
