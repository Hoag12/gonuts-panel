//! Rewrites the mod's own panel page for hosting behind the dashboard.
//!
//! Port of `panel/internal/panel/rewrite.go`: URLs become relative, the local
//! logout form points back to the hosted dashboard, the retired public-support
//! notice is removed, and per-session CSRF/pacing helpers are injected.

const CSRF_WRAPPER: &str = r#"<script>(function(){var t=document.querySelector('meta[name="gonuts-csrf"]').content;var f=window.fetch.bind(window);window.fetch=function(u,o){o=o||{};var s=typeof u==='string'?u:u.url;if(!/^[a-z]+:/i.test(s)){var h=new Headers(o.headers||{});h.set('X-Gonuts-Csrf',t);o.headers=h;}return f(u,o);};})();</script>"#;

const AUTO_ACCOUNT_SCRIPT: &str = r#"<script>(function(){function pick(){var s=document.getElementById('mobile-account');if(!s||!s.options)return;for(var i=0;i<s.options.length;i++){var o=s.options[i];if(/\(this client\)/i.test(o.textContent)&&s.value!==o.value){s.value=o.value;s.dispatchEvent(new Event('change'));return;}}}setInterval(pick,1200);})();</script>"#;

const IMAGE_FALLBACK_SCRIPT: &str = r#"<script>(function(){var tries=0;function shown(s){for(var n=s;n;n=n.parentElement){if(n.hidden)return false;}return true;}function image(){var s=document.getElementById('shot');if(!s||tries>=2||!shown(s))return;if(s.complete&&s.naturalWidth>0)return;tries++;var i=new Image();i.onload=function(){s.src=i.src;var t=document.getElementById('image-status');if(t)t.textContent='Summary loaded from the live panel.';};i.src='panel.png?t='+Date.now();}setTimeout(image,8000);setTimeout(image,16000);})();</script>"#;

const PWA_TAGS: &str = r##"<meta name="apple-mobile-web-app-capable" content="yes"><meta name="mobile-web-app-capable" content="yes"><meta name="apple-mobile-web-app-status-bar-style" content="black-translucent"><meta name="apple-mobile-web-app-title" content="GoNuts"><meta name="theme-color" content="#0b1118"><link rel="manifest" href="/manifest.json"><link rel="apple-touch-icon" sizes="180x180" href="/assets/icon-180.png"><style>body{padding-top:env(safe-area-inset-top);padding-right:env(safe-area-inset-right);padding-bottom:env(safe-area-inset-bottom);padding-left:env(safe-area-inset-left);}</style>"##;

const PANEL_PACE_SCRIPT: &str = r#"<script>(function(){var last=0;function allowed(){var now=Date.now();if(now-last<60000)return false;last=now;return true;}function wrap(){var p=window.picture;if(typeof p!=='function'||p.__gonutsPaced)return false;var paced=function(){if(!allowed())return undefined;return p.apply(this,arguments);};paced.__gonutsPaced=true;window.picture=paced;return true;}if(!wrap()){var tries=0,t=setInterval(function(){if(wrap()||++tries>40)clearInterval(t);},100);}})();</script>"#;

const OFFLINE_BADGE_SCRIPT: &str = r#"<script>(function(){function mark(){var s=document.getElementById('state');if(!s)return;fetch('state',{cache:'no-store'}).then(function(r){if(!r.ok){s.textContent='OFFLINE';s.className='bad';}}).catch(function(){s.textContent='OFFLINE';s.className='bad';});}mark();setInterval(mark,15000);})();</script>"#;

const REPLACEMENTS: &[(&str, &str)] = &[
    (
        r#"<img src="/logo.png" alt="GoNuts">"#,
        r#"<a href="/dashboard" title="Back to the dashboard"><img src="logo.png" alt="GoNuts"></a>"#,
    ),
    (
        r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#,
        r#"<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no, viewport-fit=cover">"#,
    ),
    (r#"src="/logo.png""#, r#"src="logo.png""#),
    (r#"src='/panel.png"#, r#"src='panel.png"#),
    (r#"src='/item/"#, r#"src='item/"#),
    (r#"src = '/item/'"#, r#"src = 'item/'"#),
    (r#"fetch('/state'"#, r#"fetch('state'"#),
    (r#"fetch('/api/"#, r#"fetch('api/"#),
    (r#"fetch('/act'"#, r#"fetch('act'"#),
    (
        r#"fetch('https://gonuts.at/dashboard/api/public/bugs'"#,
        r#"fetch('api/public/bugs'"#,
    ),
    ("https://gonuts.at/dashboard/bugs", "/dashboard"),
    ("https://gonuts.at/dashboard/", "/dashboard"),
    ("url(/font.ttf)", "url(font.ttf)"),
    (
        r#"<form class="out" method="post" action="/logout">"#,
        r#"<form class="out" method="get" action="/dashboard">"#,
    ),
];

pub fn rewrite(page: &str, csrf: &str) -> String {
    let mut page = page.to_owned();
    for (from, to) in REPLACEMENTS {
        page = page.replace(from, to);
    }
    page = remove_retired_notice(&page);
    let inject = format!(
        r#"<meta name="gonuts-csrf" content="{}">{PWA_TAGS}{CSRF_WRAPPER}{OFFLINE_BADGE_SCRIPT}{AUTO_ACCOUNT_SCRIPT}{IMAGE_FALLBACK_SCRIPT}"#,
        html_escape(csrf)
    );
    if let Some(index) = index_fold_ascii(&page, "<head>") {
        page.insert_str(index + "<head>".len(), &inject);
    } else {
        page.insert_str(0, &inject);
    }
    inject_tail(&page, PANEL_PACE_SCRIPT)
}

fn remove_retired_notice(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    let mut rest = page;
    while let Some(start) = find_section(rest) {
        let tag_end = rest[start..]
            .find('>')
            .map(|offset| start + offset + 1)
            .unwrap_or(rest.len());
        let is_note = rest[start..tag_end].contains(r#"role="note""#);
        if is_note
            && let Some(end) = rest[tag_end..]
                .find("</section>")
                .map(|offset| tag_end + offset + "</section>".len())
        {
            let block = &rest[start..end];
            out.push_str(&rest[..start]);
            if !block.contains("PUBLIC SUPPORT HAS ENDED") {
                out.push_str(block);
            }
            rest = &rest[end..];
            continue;
        }
        out.push_str(&rest[..tag_end]);
        rest = &rest[tag_end..];
    }
    out.push_str(rest);
    out
}

fn find_section(page: &str) -> Option<usize> {
    page.find("<section").filter(|index| {
        page[*index..]
            .get(..9)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("<section"))
    })
}

fn inject_tail(page: &str, tail: &str) -> String {
    if let Some(index) = index_fold_ascii(page, "</body>") {
        let mut out = String::with_capacity(page.len() + tail.len());
        out.push_str(&page[..index]);
        out.push_str(tail);
        out.push_str(&page[index..]);
        out
    } else {
        format!("{page}{tail}")
    }
}

fn index_fold_ascii(haystack: &str, needle: &str) -> Option<usize> {
    let needle = needle.as_bytes();
    let haystack = haystack.as_bytes();
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn html_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&#34;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}
