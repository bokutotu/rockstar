//! Headless application E2E regression tests targeting every previously failing
//! or silently misrendered LaTeX / Markdown math case.
//!
//! Each test boots the full Rockstar application (`WorkspaceWindow` + `ChatPane` +
//! `MarkdownContent` + custom Markdown parser + `MathPlugin` + patched `latex-rust` +
//! GPUI `SvgRenderer`) in headless GPUI (`#[gpui_kit::test]`) and asserts directly
//! against the rendered accessibility tree (`Role::Math` / `Role::Alert`).

use std::{path::PathBuf, sync::Arc};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, Image, ImageFormat, Role, SvgRenderer, TestAppContext,
    test::{TestQueryExt as _, TestWindowExt as _},
};
use rockstar::{
    agent::{AgentEvent, Message},
    math::{MathMode, render_math_svg_with_ast},
    open_headless_chat_app,
};

/// Run enough frame + background-executor cycles for Markdown parsing,
/// async `MathPlugin` rendering, and GPUI `ImageDecoder` (`SvgRenderer`)
/// rasterization to complete.
fn settle_headless_app(window: AnyWindowHandle, cx: &mut TestAppContext) {
    for _ in 0..8 {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .expect("render headless frame");
    }
}

/// Launch Rockstar headlessly with `markdown` as an assistant message, settle
/// all async math + SVG decoding work, assert ZERO `Role::Alert` error fallbacks,
/// and return `(label, width, height)` for every rendered `Role::Math` element.
fn run_headless_math_doc(
    markdown: &str,
    cx: &mut TestAppContext,
) -> Vec<(String, f32, f32)> {
    let root = PathBuf::from("/tmp");
    let (window, _backend) = cx
        .update(|cx| open_headless_chat_app(root, vec![Message::Assistant(markdown.to_string())], cx))
        .expect("boot headless Rockstar app");

    settle_headless_app(window, cx);

    cx.update_window(window, |_, window, _| {
        let alerts = window.find_all_by_role(Role::Alert);
        if !alerts.is_empty() {
            let messages: Vec<String> = alerts
                .iter()
                .map(|snap| snap.label().unwrap_or("<no label>").to_string())
                .collect();
            panic!(
                "Expected 0 math render/decode errors in headless window, found {}:\n{}",
                messages.len(),
                messages.join("\n")
            );
        }

        window
            .find_all_by_role(Role::Math)
            .into_iter()
            .map(|snap| {
                let b = snap.bounds();
                (
                    snap.label().unwrap_or_default().to_string(),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                )
            })
            .collect()
    })
    .expect("inspect headless window")
}

fn assert_has_math(rendered: &[(String, f32, f32)], expected_label: &str) {
    let found = rendered
        .iter()
        .find(|(label, _, _)| label == expected_label);
    let Some((_, w, h)) = found else {
        let labels: Vec<&str> = rendered.iter().map(|(l, _, _)| l.as_str()).collect();
        panic!(
            "Missing expected math element {expected_label:?}.\nRendered math elements:\n{labels:#?}"
        );
    };
    assert!(
        *w > 0.0 && *h > 0.0,
        "Math element {expected_label:?} rendered with zero bounds ({w}x{h})"
    );
}

#[gpui_kit::test]
fn headless_app_markdown_delimiters_tables_and_currency(cx: &mut TestAppContext) {
    let md = concat!(
        "$$\\begin{aligned}\na &= b\n\\end{aligned}$$\n\n",
        "$$ x^2\n+ 1\n$$\n\n",
        "$$\nx^2 + 1 $$\n\n",
        "$$E = mc^2$$\n\n",
        "Inline \\(a + b\\) and display:\n\n",
        "\\[c + d\\]\n\n",
        "\\[\ne + f\n\\]\n\n",
        "```math\ng + h\n```\n\n",
        "```latex\ni + j\n```\n\n",
        "Spaces: $ p^2 $ and nested: $\\text{if $q>0$}$.\n\n",
        "価格は$5で、式は$k^2$です。English: area $m^2$ costs $5 and $10.\n\n",
        "| abs | cond | norm | double |\n",
        "| --- | --- | --- | --- |\n",
        "| $|x|$ | $P(A|B)$ | $\\|v\\|$ | $$u | w$$ |\n",
    );

    let rendered = run_headless_math_doc(md, cx);

    // Block math cases (including single-line `$$E = mc^2$$`, `\[...\]`, fenced math/latex,
    // and content on opening/closing `$$` lines without losing `x^2` or `\begin{aligned}`).
    assert_has_math(&rendered, "block:\\begin{aligned}\na &= b\n\\end{aligned}");
    assert_has_math(&rendered, "block:x^2\n+ 1");
    assert_has_math(&rendered, "block:x^2 + 1");
    assert_has_math(&rendered, "block:E = mc^2");
    assert_has_math(&rendered, "block:c + d");
    assert_has_math(&rendered, "block:e + f");
    assert_has_math(&rendered, "block:g + h");
    assert_has_math(&rendered, "block:i + j");

    // Inline math cases (`\(...\)`, `$ p^2 $`, nested `$` inside `\text{...}`,
    // formulas after Japanese & English currency, and pipes inside GFM tables).
    assert_has_math(&rendered, "inline:a + b");
    assert_has_math(&rendered, "inline:p^2");
    assert_has_math(&rendered, "inline:\\text{if $q>0$}");
    assert_has_math(&rendered, "inline:k^2");
    assert_has_math(&rendered, "inline:m^2");
    assert_has_math(&rendered, "inline:|x|");
    assert_has_math(&rendered, "inline:P(A|B)");
    assert_has_math(&rendered, "inline:\\|v\\|");
    assert_has_math(&rendered, "inline:u | w");

    // Currency MUST NOT be misparsed as math.
    assert!(
        !rendered.iter().any(|(l, _, _)| l.contains("5で、式は") || l.contains("5 and ")),
        "Currency text was erroneously parsed as math: {rendered:#?}"
    );
}

#[gpui_kit::test]
fn headless_app_japanese_and_cjk_in_math(cx: &mut TestAppContext) {
    let md = concat!(
        "$$\n\\text{合計} = \\sum_{i=1}^n x_i\n$$\n\n",
        "$$\n\\begin{cases}\n1 & (x > 0\\text{ のとき}) \\\\\n0 & (x \\le 0\\text{ のとき})\n\\end{cases}\n$$\n\n",
        "表の確率は $P(\\text{表}) = \\frac{1}{2}$、注記 $\\text{（注意）}$。\n",
    );

    let rendered = run_headless_math_doc(md, cx);
    assert_has_math(&rendered, "block:\\text{合計} = \\sum_{i=1}^n x_i");
    assert_has_math(
        &rendered,
        "block:\\begin{cases}\n1 & (x > 0\\text{ のとき}) \\\\\n0 & (x \\le 0\\text{ のとき})\n\\end{cases}",
    );
    assert_has_math(&rendered, "inline:P(\\text{表}) = \\frac{1}{2}");
    assert_has_math(&rendered, "inline:\\text{（注意）}");
}

#[gpui_kit::test]
fn headless_app_environments_and_row_breaks(cx: &mut TestAppContext) {
    // Pack into inline/block paragraphs so all cases stay mounted in the headless viewport.
    let cases = [
        r"\begin{align*} a &= b \\ c &= d \end{align*}",
        r"\begin{equation*} E = mc^2 \end{equation*}",
        r"\begin{gather*} a = 1 \\ b = 2 \end{gather*}",
        r"\begin{gathered} a = 1 \\ b = 2 \end{gathered}",
        r"\begin{multline*} a + b \\ + c \end{multline*}",
        r"\begin{flalign*} a &= b \end{flalign*}",
        r"\begin{alignat*}{2} a &= b & c &= d \end{alignat*}",
        r"\begin{alignedat}{2} a &= b & c &= d \end{alignedat}",
        r"\begin{eqnarray*} a &=& b \end{eqnarray*}",
        r"\begin{smallmatrix} a & b \\ c & d \end{smallmatrix}",
        r"\begin{dcases} \frac{1}{2} & x > 0 \\ 0 & x \le 0 \end{dcases}",
        r"\begin{cases*} x & x \ge 0 \\ -x & x < 0 \end{cases*}",
        r"\begin{rcases} a \\ b \end{rcases}",
        r"\begin{pmatrix*}[r] -1 & 2 \\ 3 & -4 \end{pmatrix*}",
        r"\begin{bmatrix*}[r] -1 & 2 \\ 3 & -4 \end{bmatrix*}",
        r"\sum_{\begin{subarray}{c} i \in I \\ j \in J \end{subarray}} a_{ij}",
        r"\begin{array}[t]{@{}l|*{2}{c}:r@{}} \multicolumn{2}{c}{x} & y & z \\ \cline{1-2} 1 & 2 & 3 & 4 \end{array}",
        r"\begin{align} a &= 1 \\ \shortintertext{and} b &= 2 \end{align}",
        r"\begin{pmatrix} \hdotsfor{2} \\ 1 & 2 \end{pmatrix}",
        r"\begin{aligned}[t] a &= 1 \\[6pt] b &= 2 \\* c &= 3 \end{aligned}",
        r"\begin{aligned} y &= \left( a + b \\ &+ c \right) \end{aligned}",
        r"x = 1 \\ y = 2",
    ];

    let md: String = cases
        .iter()
        .map(|expr| format!("${expr}$"))
        .collect::<Vec<_>>()
        .join(" ");

    let rendered = run_headless_math_doc(&md, cx);
    assert_eq!(
        rendered.len(),
        cases.len(),
        "All {} environment cases must render cleanly",
        cases.len()
    );
    for expr in cases {
        assert_has_math(&rendered, &format!("inline:{expr}"));
    }
}

#[gpui_kit::test]
fn headless_app_commands_colors_units_and_text_mode(cx: &mut TestAppContext) {
    let cases = [
        // Operators & modulo
        r"\operatorname*{argmin}_{\theta} \mathcal{L}(\theta)",
        r"\operatorname{arg\,max}_x f(x)",
        r"\operatorname{L_2}",
        r"\argmax_x f(x) + \argmin_y g(y) + \hom(A,B)",
        r"a \equiv b \pmod{p}, c \bmod d, e \mod f, g \pod{n}",
        r"\iiiint_V f + \idotsint g + \oiiint h + \smallint u + \bigodot_i x_i",
        r"\varlimsup a_n + \varliminf b_n + \injlim A_i + \projlim B_i",
        // Delimiters
        r"\left( x \middle| y \right)",
        r"\left\{ x \in \mathbb{R} \middle\vert x > 0 \right\}",
        r"\left\lbrace x \right\rbrace + \left\lbrack y \right\rbrack + \left\llbracket z \right\rrbracket",
        // Fonts & math classes
        r"\bm{v} + \bm{\alpha} + \mathds{1} + \Bbb{R} + \mathnormal{x} + \mathbfit{y}",
        r"\rm x + \bf y",
        r"\mathord{a} \mathbin{+} \mathrel{:=} \mathop{\mathrm{tr}} \mathopen{[} b \mathclose{]} \mathpunct{:} \mathinner{c}",
        // Symbols, arrows, accents, stacks
        r"f \coloneqq g \eqqcolon h, A \supsetneq B, A \smallsetminus B, \varGamma + \varOmega",
        r"90\degree, \AA, \yen 100",
        r"\widecheck{xyz} + \overbracket{a+b} + \underbracket{c+d}",
        r"\sideset{_a^b}{_c^d}\sum + \prescript{14}{6}{\mathrm{C}} + {a \atop b}",
        r"A \xRightarrow{f} B \xmapsto{g} C \xleftrightarrow{h} D \xhookrightarrow{i} E",
        // Spacing, units, boxes, colors, sizing, macros
        r"a \enspace b \thinspace c \medspace d \thickspace e \negthinspace f",
        r"a \kern 2pt b \mkern 3mu c \mskip 3mu d \mspace{3mu} e \vspace{1em} f",
        r"a \hspace{1ex} b \hspace{1cm} c \hspace{2mm} d \hspace{10px} e",
        r"\sqrt{\smash[b]{y}} + \sum_{\mathclap{1 \le i \le 10}} x_i + \sqrt{\mathstrut a} + \raisebox{2pt}{x}",
        r"\textcolor{orange}{a} \textcolor{teal}{b} \textcolor{purple}{c} \textcolor{gray}{d} \textcolor{#ff0000}{e} \textcolor{red!50!blue}{f}",
        r"{\color{#3b82f6} x^2} + \large x + \small y + \tiny z + \eqref{eq:1}",
        r"\newcommand{\R}{\mathbb{R}} x \in \R",
        r"\def\v{\mathbf{v}} A\v = \lambda\v",
        r"\ce{H2O + CO2 -> H2CO3}",
        r"\bra{\psi}\ket{\phi} + \braket{a|b} + \href{https://example.com}{x}",
        // Text mode & syntax edge cases
        r#"\text{a\,b \emph{hi} \color{red}c \LaTeX\ Poincar\'e Schr\"odinger foo_bar 50% off}"#,
        r"\textnormal{a} + \textup{b} + \hbox{c} + \emph{d}",
        r"a \over b",
        r"n \choose k",
        r"_n C_r + ^n C_r",
        r"\hat{} + \overline{} + {\displaystyle} + \fbox{$E = mc^2$}",
    ];

    let md: String = cases
        .iter()
        .map(|expr| format!("\\({expr}\\)"))
        .collect::<Vec<_>>()
        .join(" ");

    let rendered = run_headless_math_doc(&md, cx);
    assert_eq!(
        rendered.len(),
        cases.len(),
        "All {} command/style/text cases must render cleanly",
        cases.len()
    );
}

#[gpui_kit::test]
fn headless_app_zero_dimensions_extreme_width_and_streaming(cx: &mut TestAppContext) {
    // 1. Zero-dimension and extremely wide formula (previously failed GPUI `InvalidSize`).
    let wide = format!("{}x", "x + ".repeat(5000));
    let md = format!(
        "Zero dims: ${{}}$ $\\quad$ $\\strut$ $\\hphantom{{x}}$ $\\vphantom{{x}}$ $\\hspace{{1em}}$ $\\label{{eq:1}}$ $\\nonumber$ $\\big.$ ${{\\color{{red}}}}$ $\\text{{}}$ $\\text{{ }}$ $\\rule{{1em}}{{0.1pt}}$\n\n$$\n$$\n\n$$\n{wide}\n$$\n"
    );
    let rendered = run_headless_math_doc(&md, cx);
    assert_has_math(&rendered, &format!("block:{wide}"));
    assert_has_math(&rendered, "inline:{}");
    assert_has_math(&rendered, "inline:\\quad");

    // 2. Streaming chunks splitting block + inline math mid-formula in the live headless app.
    let (window, backend) = cx
        .update(|cx| open_headless_chat_app(PathBuf::from("/tmp"), Vec::new(), cx))
        .expect("boot headless Rockstar app for streaming");
    settle_headless_app(window, cx);

    let chunks = [
        "導出:\n\n$$\\begin{align",
        "*}\n(a+b)^2 &= a^2 + 2ab + b^2 \\\\[6pt]\n",
        "&= \\text{合計}\n\\end{align*}$$\n\n",
        "ここで価格は$5で、式は$\\bm{v} ",
        "\\coloneqq \\operatorname*{argmin}_x f(x)$です。",
    ];
    let full: String = chunks.concat();
    backend.events.try_send(AgentEvent::AssistantStarted).unwrap();
    for chunk in chunks {
        backend
            .events
            .try_send(AgentEvent::AssistantTextDelta(chunk.to_string()))
            .unwrap();
        settle_headless_app(window, cx);
    }
    backend
        .events
        .try_send(AgentEvent::AssistantFinished(full))
        .unwrap();
    settle_headless_app(window, cx);

    cx.update_window(window, |_, window, _| {
        let alerts = window.find_all_by_role(Role::Alert);
        assert!(
            alerts.is_empty(),
            "Streaming math left error alerts: {:?}",
            alerts.iter().map(|a| a.label()).collect::<Vec<_>>()
        );
        let maths: Vec<(String, f32, f32)> = window
            .find_all_by_role(Role::Math)
            .into_iter()
            .map(|s| {
                let b = s.bounds();
                (
                    s.label().unwrap_or_default().to_string(),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                )
            })
            .collect();
        assert_has_math(
            &maths,
            "block:\\begin{align*}\n(a+b)^2 &= a^2 + 2ab + b^2 \\\\[6pt]\n&= \\text{合計}\n\\end{align*}",
        );
        assert_has_math(
            &maths,
            "inline:\\bm{v} \\coloneqq \\operatorname*{argmin}_x f(x)",
        );
    })
    .expect("verify streamed headless window");
}

#[test]
fn silent_misrendering_invariants() {
    // 1. `\\[6pt]` and `\\*` must NOT leak `[6pt]` or `*` as literal math atoms.
    let (gold, _) = render_math_svg_with_ast(
        r"\begin{aligned}[t] a &= 1 \\[6pt] b &= 2 \\* c &= 3 \end{aligned}",
        MathMode::Block,
    )
    .expect("aligned with [t], \\[6pt], \\\\*");
    assert!(!gold.contains("\"6\""), "6pt leaked into AST: {gold}");
    assert!(!gold.contains("\"p\""), "6pt leaked into AST: {gold}");
    assert!(!gold.contains("\"t\""), "[t]/6pt leaked into AST: {gold}");
    assert!(!gold.contains("\"*\""), "* leaked into AST: {gold}");

    // 2. `\operatorname{arg\,max}` must NOT turn `\,` into a literal comma `,`.
    let (gold, _) =
        render_math_svg_with_ast(r"\operatorname{arg\,max}_x f(x)", MathMode::Block)
            .expect("operatorname arg\\,max");
    assert!(
        !gold.contains("arg,max"),
        "thin space turned into comma in AST: {gold}"
    );

    // 3. `f(x)~dx` must parse `~` as space, NOT literal tilde atom.
    let (gold, _) =
        render_math_svg_with_ast(r"f(x)~dx", MathMode::Inline).expect("tilde non-breaking space");
    assert!(!gold.contains("\"~\""), "tilde rendered literally: {gold}");

    // 4. Japanese CJK characters must emit `<text>` fallback in SVG and decode cleanly in GPUI.
    let (_, svg) = render_math_svg_with_ast(r"\text{合計}", MathMode::Inline)
        .expect("Japanese text math");
    let svg = svg.expect("expected non-empty SVG");
    assert!(
        svg.contains("<text ") && svg.contains(">合</text>") && svg.contains(">計</text>"),
        "Expected CJK SVG <text> fallback, got:\n{svg}"
    );
    let image = Image::from_bytes(ImageFormat::Svg, svg.into_bytes());
    image
        .to_image_data(SvgRenderer::new(Arc::new(())))
        .expect("GPUI SvgRenderer must rasterize CJK math SVG");
}
