// Chromium sends WebAuthn requests here after its origin and policy checks.
// The extension runs in its own document and has no access to site pages.
const api = chrome.webAuthenticationProxy;
const utf8 = new TextEncoder();
const encode = bytes => bytes.toBase64({ alphabet: "base64url", omitPadding: true });
const digest = async bytes => new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
let attached = false;
// If the previous extension renderer exited, Chromium may still have
// outstanding callbacks for this extension. Detach only our own proxy.
let transition = api.detach();
let sequence = 0;
let pending;

function requireValue(valid) {
    if (!valid)
        throw new Error("Invalid passkey request or response");
}

function decode(value, limit) {
    requireValue(typeof value === "string" && value.length && value.length <= Math.ceil(limit * 4 / 3));
    const bytes = Uint8Array.fromBase64(value, { alphabet: "base64url" });
    requireValue(bytes.length <= limit && encode(bytes) === value);
    return bytes;
}

function post(message) {
    const text = JSON.stringify(message);
    requireValue(utf8.encode(text).length <= 24576 && globalThis.oloPasskeys(text));
}

function deny(job, name = "NotAllowedError") {
    if (pending === job)
        pending = undefined;
    // Chromium can cancel a request before it receives our reply.
    job.complete({ requestId: job.requestId, error: { name, message: "Olo Passwords declined the request" } }).catch(() => {});
}

async function begin(create, { requestId, requestDetailsJson }) {
    const complete = create ? reply => api.completeCreateRequest(reply) : reply => api.completeGetRequest(reply);
    const job = { id: ++sequence, requestId, create, complete };
    if (!attached || pending)
        return deny(job);
    pending = job;
    try {
        requireValue(requestDetailsJson.length <= 65536);
        const options = JSON.parse(requestDetailsJson);
        const { oloFrame: frame, oloConditional: conditional } = options;
        requireValue(typeof frame === "string" && /^[0-9A-F]{1,8}-[0-9A-F]{32}$/.test(frame));
        requireValue(typeof conditional === "boolean" && !(conditional && create));
        const { origin, sameOriginWithAncestors } = options.extensions.remoteDesktopClientOverride;
        const site = new URL(origin);
        requireValue(sameOriginWithAncestors === true && site.origin === origin);
        const rp = create ? options.rp.id : options.rpId;
        requireValue(typeof rp === "string" && rp.length <= 253 && (site.hostname === rp || site.hostname.endsWith("." + rp)));
        const ext = options.extensions;
        if (ext.appid !== undefined || ext.appIdExclude !== undefined || ext.payment || ext.enforceCredentialProtectionPolicy || ext.largeBlob?.support === "required")
            return deny(job, "NotSupportedError");
        const list = (create ? options.excludeCredentials : options.allowCredentials) ?? [];
        requireValue(Array.isArray(list) && list.length <= 128);
        let total = 0;
        const ids = list.map(item => {
            requireValue(item.type === "public-key");
            total += decode(item.id, 1024).length;
            requireValue(total <= 12288);
            return item.id;
        });
        const request = { url: origin, top: origin, rp_id: rp, ids, external: false, conditional };
        const type = create ? "webauthn.create" : "webauthn.get";
        const challenge = options.challenge;
        decode(challenge, 32768);
        const clientData = utf8.encode(JSON.stringify({ type, challenge, origin, crossOrigin: false }));
        if (create) {
            if (options.authenticatorSelection?.authenticatorAttachment === "cross-platform"
                || !options.pubKeyCredParams.some(item => item.type === "public-key" && item.alg === -7))
                return deny(job, "NotSupportedError");
            const { user } = options;
            decode(user.id, 64);
            for (const name of [options.rp.name, user.name, user.displayName])
                requireValue(typeof name === "string" && name.length <= 512);
            Object.assign(request, { rp_name: options.rp.name, user_id: user.id, user_name: user.name, display_name: user.displayName });
        } else {
            request.client_data_hash = encode(await digest(clientData));
        }
        job.rpHash = await digest(utf8.encode(rp));
        job.clientData = encode(clientData);
        job.ids = ids;
        job.credProps = ext.credProps;
        job.verify = (create ? options.authenticatorSelection?.userVerification : options.userVerification) === "required";
        if (pending === job)
            post({ kind: "request", id: job.id, frame, sameOriginWithAncestors, request });
    } catch {
        if (pending === job)
            deny(job);
    }
}

function credential(job, result) {
    const id = result.credential_id;
    const raw = decode(id, 1024);
    const auth = decode(result.authenticator_data, 8192);
    requireValue(auth.length >= 37 && job.rpHash.every((byte, i) => byte === auth[i]));
    requireValue((auth[32] & 1) && (!job.verify || (auth[32] & 4)));
    const response = { clientDataJSON: job.clientData, authenticatorData: result.authenticator_data };
    const clientExtensionResults = {};
    if (job.create) {
        requireValue(result.type === "passkey_created" && !job.ids.includes(id) && (auth[32] & 64));
        requireValue(raw.length === auth[53] * 256 + auth[54] && raw.every((byte, i) => byte === auth[55 + i]));
        decode(result.attestation_object, 12288);
        decode(result.public_key, 1024);
        Object.assign(response, { attestationObject: result.attestation_object, publicKey: result.public_key,
            publicKeyAlgorithm: -7, transports: ["internal"] });
        if (job.credProps)
            clientExtensionResults.credProps = { rk: true };
    } else {
        requireValue(result.type === "assertion" && (!job.ids.length || job.ids.includes(id)));
        decode(result.signature, 1024);
        decode(result.user_handle, 64);
        response.signature = result.signature;
        response.userHandle = result.user_handle;
    }
    return { id, rawId: id, type: "public-key", authenticatorAttachment: "platform", response, clientExtensionResults };
}

globalThis.oloComplete = (id, payload) => {
    const job = pending;
    if (!job || job.id !== id)
        return;
    if (job.create && payload === "exists")
        return deny(job, "InvalidStateError");
    try {
        const responseJson = JSON.stringify(credential(job, JSON.parse(payload)));
        pending = undefined;
        job.complete({ requestId: job.requestId, responseJson }).catch(() => deny(job));
    } catch {
        deny(job);
    }
};

api.onCreateRequest.addListener(request => begin(true, request));
api.onGetRequest.addListener(request => begin(false, request));
api.onRequestCanceled.addListener(requestId => {
    if (pending?.requestId === requestId) {
        const { id } = pending;
        pending = undefined;
        post({ kind: "cancel", id });
    }
});
api.onIsUvpaaRequest.addListener(({ requestId }) => api.completeIsUvpaaRequest({ requestId, isUvpaa: attached }));

// A settings change can arrive while Chromium is still attaching the proxy.
globalThis.oloEnabled = (enabled, revision) => {
    transition = transition.then(async () => {
        if (enabled && !attached) {
            attached = !await api.attach();
        } else if (!enabled && attached) {
            // Detach aborts the browser request without a cancellation
            // event. Discard work still computing client data as well.
            pending = undefined;
            attached = false;
            await api.detach();
        }
    }).catch(() => { attached = false; }).then(() => post({ kind: "attached", attached, revision }));
};
post({ kind: "ready" });
