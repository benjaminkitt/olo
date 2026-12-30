R"JS(
// Keep only node identities for this document. Passwords reads the QR
// code and asks before adding or replacing a login's authenticator.
const scannedSetupImages = new WeakSet();
let setupImageCount = 0;
async function accountSetup() {
    const doc = document, site = location.origin;
    function active() {
        return self === top && self.isSecureContext && self.origin === site && location.origin === site &&
            (location.protocol === 'https:' || (location.protocol === 'http:' &&
                ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname))) &&
            doc === document && doc.visibilityState === 'visible' && !doc.prerendering;
    }
    if (!active() || !doc.body || setupImageCount >= 16) return '';
    const visibility = {opacityProperty: true, visibilityProperty: true, contentVisibilityAuto: true};
    const label = /authenticator|two[- ]factor|two[- ]step|\b2fa\b|one[- ]time|qr code|scan the|\btotp\b|\bmfa\b/i;
    function instructions(element) {
        for (const name of ['alt', 'aria-label']) {
            const text = element.getAttribute(name);
            if (text && text.length <= 256 && label.test(text)) return true;
        }
        let parent = element.parentElement;
        for (let depth = 0; parent && depth < 3; ++depth, parent = parent.parentElement) {
            const nodes = doc.createTreeWalker(parent);
            for (let i = 0, node; i < 128 && (node = nodes.nextNode()); ++i) {
                if (node.nodeType !== Node.TEXT_NODE || node.length >= 512) continue;
                const owner = node.parentElement;
                if (!owner || owner.closest('script,style,textarea,[contenteditable]') ||
                    !label.test(node.data) || !owner.checkVisibility(visibility)) continue;
                const range = doc.createRange();
                range.selectNodeContents(node);
                const r = range.getBoundingClientRect();
                if (r.width && r.height && r.left < innerWidth && r.top < innerHeight && r.right > 0 && r.bottom > 0) return true;
            }
        }
        return false;
    }
    function square(width, height) {
        return width > 0 && height > 0 && Math.abs(width - height) * 8 <= Math.max(width, height);
    }
    function visible(element, rect) {
        if (!element.isConnected || element.ownerDocument !== doc || !square(rect.width, rect.height) ||
            Math.min(rect.width, rect.height) < 90 || Math.max(rect.width, rect.height) > 600 ||
            rect.left < 0 || rect.top < 0 || rect.right > innerWidth || rect.bottom > innerHeight ||
            !element.checkVisibility(visibility)) return false;
        // drawImage reads the source. Skip a larger picture clipped to a square.
        const style = getComputedStyle(element);
        if (style.clipPath !== 'none' || style.maskImage !== 'none' || style.filter !== 'none' ||
            style.objectFit === 'cover' || style.objectFit === 'none') return false;
        for (const x of [.1, .5, .9]) {
            for (const y of [.1, .5, .9]) {
                if (!element.contains(doc.elementFromPoint(rect.left + rect.width * x, rect.top + rect.height * y))) return false;
            }
        }
        return true;
    }
    function allowedImage(element) {
        if (!element.complete || !square(element.naturalWidth, element.naturalHeight)) return false;
        const src = element.currentSrc;
        if (/^data:image\/(png|gif|jpeg|webp|svg\+xml)[;,]/i.test(src)) return src.length <= 2 * 1024 * 1024;
        if (!src || src.length > 8192) return false;
        const url = new URL(src);
        return url.origin === site && !url.username && !url.password &&
            (url.protocol === location.protocol || url.protocol === 'blob:');
    }
    // Inline codes normally use paths or a grid of rectangles. Draw only
    // that geometry. Never serialize the page or fetch an SVG reference.
    function drawCode(svg, box, context) {
        const nodes = doc.createTreeWalker(svg, NodeFilter.SHOW_ELEMENT);
        let count = 0, remaining = 128 * 1024;
        for (let node; (node = nodes.nextNode());) {
            if (++count > 4096) return false;
            if (node instanceof SVGGElement || node.localName === 'title' || node.localName === 'desc') continue;
            if (!node.checkVisibility(visibility)) continue;
            let shape;
            if (node instanceof SVGPathElement) {
                const path = node.getAttribute('d') || '';
                if ((remaining -= path.length) < 0) return false;
                shape = new Path2D(path);
            } else if (node instanceof SVGRectElement) {
                shape = new Path2D();
                shape.rect(node.x.baseVal.value, node.y.baseVal.value, node.width.baseVal.value, node.height.baseVal.value);
            } else return false;
            const matrix = node.getScreenCTM(), style = getComputedStyle(node);
            if (!matrix || style.fill.includes('url(') || style.stroke.includes('url(')) return false;
            context.resetTransform();
            context.scale(context.canvas.width / box.width, context.canvas.height / box.height);
            context.translate(-box.left, -box.top);
            context.transform(matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f);
            if (style.fill !== 'none') {
                context.fillStyle = style.fill;
                context.fill(shape, style.fillRule);
            }
            if (style.stroke !== 'none') {
                context.strokeStyle = style.stroke;
                context.lineWidth = parseFloat(style.strokeWidth);
                context.stroke(shape);
            }
        }
        return count > 0;
    }
    const nodes = doc.createTreeWalker(doc.body);
    for (let n = 0, images = 0, element; n < 4096 && images < 48 && (element = nodes.nextNode()); ++n) {
        const image = element instanceof HTMLImageElement, svg = element instanceof SVGSVGElement;
        if (!image && !svg && !(element instanceof HTMLCanvasElement)) continue;
        ++images;
        if (scannedSetupImages.has(element)) continue;
        if (element instanceof HTMLCanvasElement && !square(element.width, element.height)) continue;
        const box = element.getBoundingClientRect();
        const width = Math.ceil(box.width * devicePixelRatio), height = Math.ceil(box.height * devicePixelRatio);
        if (width > 1200 || height > 1200 || !visible(element, box) || !instructions(element)) continue;
        let canvas;
        try {
            if (image && !allowedImage(element)) continue;
            const source = image && element.currentSrc;
            scannedSetupImages.add(element);
            ++setupImageCount;
            canvas = new OffscreenCanvas(width, height);
            const context = canvas.getContext('2d');
            context.fillStyle = 'white';
            context.fillRect(0, 0, width, height);
            if (svg) {
                if (!drawCode(element, box, context)) return '';
            } else {
                context.drawImage(element, 0, 0, width, height);
            }
            const blob = await canvas.convertToBlob({type: 'image/png'});
            if (blob.size > 1536 * 1024 || blob.type !== 'image/png') return '';
            const bytes = new Uint8Array(await blob.arrayBuffer());
            try {
                if (!active() || !visible(element, element.getBoundingClientRect()) ||
                    (image && source !== element.currentSrc) || !instructions(element)) return '';
                return bytes.toBase64();
            } finally {
                bytes.fill(0);
            }
        } catch {
            // A cross-origin redirect or a tainted canvas cannot provide pixels.
            return '';
        } finally {
            if (canvas) canvas.width = 0;
        }
    }
    return '';
}
)JS"
