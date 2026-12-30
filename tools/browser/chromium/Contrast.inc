// Included in the per-document isolated world in Theme.cpp.
R"JS(
    // Blink adapts background and ink separately. For instance it can
    // leave a yellow button yellow but turn its black label white.
    // Use an unplayed constant effect so the page keeps its inline styles,
    // classes and stylesheets. No timeline is running between changes.
    const adjustments = new Map();
    let listening = false, pending;
    const rgb = value => {
        const m = /^rgb\((\d+), (\d+), (\d+)\)$/.exec(value);
        return m && [+m[1], +m[2], +m[3]];
    };
    const luma = c => .2126*c[0] + .7152*c[1] + .0722*c[2];
    const spread = c => Math.max(...c) - Math.min(...c);

    function badge(img) {
        // Limit this to small, local, transparent marks. Never sample
        // photos, video, cross-origin content, or a page's own canvas.
        if (!img.complete || !img.naturalWidth || img.naturalWidth > 4096 || img.naturalHeight > 4096
            || img.width > 440 || img.height > 176 || !img.currentSrc
            || !(img.closest('header,nav,a') || /logo|wordmark/i.test(img.alt))
            || !img.currentSrc.startsWith(location.origin + '/') || getComputedStyle(img).filter !== 'none')
            return;
        try {
            const ctx = new OffscreenCanvas(24,24).getContext('2d');
            ctx.drawImage(img,0,0,24,24);
            const pixels = ctx.getImageData(0,0,24,24).data;
            let count = 0, deep = 0, clear = 0;
            for (let i=0; i<pixels.length; i+=4) {
                if (pixels[i+3] < 24) ++clear;
                if (pixels[i+3] < 100) continue;
                ++count;
                if (luma(pixels.subarray(i,i+3)) < 84) ++deep;
            }
            if (count >= 8 && clear >= 80 && deep > .88*count)
                return {colorScheme:'only light',filter:'invert(1) hue-rotate(180deg)'};
        } catch {}
    }

    function repair(el) {
        // A small callout may use a single background behind a heading,
        // a download link and an icon. Look through transparent wrappers.
        const style = getComputedStyle(el);
        const ink = rgb(style.color);
        if (!ink) return;
        let paper;
        for (let node=el, i=0; node && i<8; node=node.parentElement, ++i) {
            const css = node === el ? style : getComputedStyle(node);
            if (css.backgroundImage !== 'none' || css.colorScheme.includes('only')) return;
            if (css.backgroundColor === 'rgba(0, 0, 0, 0)') continue;
            paper = rgb(css.backgroundColor);
            if (!paper) return;
            break;
        }
        if (paper && luma(paper)>159 && spread(paper)>78) {
            if (el instanceof HTMLImageElement) return {colorScheme:'only light'};
            if (luma(ink)<108)
                return {colorScheme:'only light',color:luma(ink)<32 ? style.color : 'rgb(12,12,12)'};
            return;
        }
        if (paper && (spread(paper)>62 || luma(paper)<188)) return;
        if (el instanceof HTMLImageElement) return badge(el);
        if (el.localName !== 'a' || !el.childNodes.length || el.childElementCount
            || rgb(style.backgroundColor) || spread(ink)<52 || luma(ink)>158)
            return;
        // A colored text link on converted paper needs more light than
        // Blink's default, especially through the desktop night filter.
        const amount = (192-luma(ink))/(255-luma(ink));
        const tint = ink.map(v => Math.round(v+(255-v)*amount));
        return {colorScheme:'only light',color:'rgb('+tint.join(',')+')'};
    }
    function scan() {
        pending = 0;
        if (!listening || document.hidden || !document.body) return;
        for (const [node,entry] of adjustments) {
            if (node.isConnected && entry.source === node.currentSrc) continue;
            entry.effect.cancel();
            adjustments.delete(node);
        }
        const work = [];
        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
        // Bound the work even on long, continuously growing feeds.
        for (let i=0, candidates=0, logos=0; i<2500 && candidates<160 && adjustments.size+work.length<96; ++i) {
            const el = walker.nextNode();
            if (!el) break;
            if (!el.matches('a,button,input[type=submit],input[type=button],[role=button],img,table,mark,strong') || adjustments.has(el)) continue;
            if (el instanceof HTMLImageElement && ++logos>16) continue;
            ++candidates;
            const box = el.getBoundingClientRect();
            if (!box.width || !box.height || box.bottom<0 || box.top>innerHeight*1.5 || box.width>innerWidth*.95 || box.height>190)
                continue;
            const fix = repair(el);
            if (fix) work.push([el,fix]);
        }
        for (const [node,fix] of work) {
            const effect = new Animation(new KeyframeEffect(node, [fix,fix], {fill:'both'}), null);
            effect.currentTime = 0;
            adjustments.set(node, {effect,source:node.currentSrc});
        }
    }
    function queueScan(event) {
        if (!pending && listening && !document.hidden &&
            (event?.type !== 'load' || event.target instanceof HTMLImageElement))
            pending = requestAnimationFrame(scan);
    }
    function contrast(on) {
        if (on && listening) {
            queueScan();
            return;
        }
        if (listening) {
            listening = false;
            cancelAnimationFrame(pending);
            pending = 0;
            for (const {effect} of adjustments.values()) effect.cancel();
            adjustments.clear();
            removeEventListener('load', queueScan, true);
            document.removeEventListener('scrollend', queueScan);
        }
        if (!on) return;
        listening = true;
        addEventListener('load', queueScan, {capture:true, passive:true});
        document.addEventListener('scrollend', queueScan, {passive:true});
        // A live switch enables Blink's dark paint as soon as the
        // isolated world returns. Keep yellow controls readable on
        // its very first frame.
        scan();
    }
)JS"
