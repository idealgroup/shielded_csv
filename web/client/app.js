console.log('Bitcoin App started')
const API = '';
const clientWalletModule = import(`/client-wallet.bundle.js?v=2026091616`);
const SEEN_INCOMING_TRANSFERS_KEY = 'seen_incoming_transfers';
const LIGHTNING_MAX_FEE_SATS = 100;
const WALLET_EVENT_REFRESH_DELAY_MS = 300;
const WALLET_FALLBACK_POLL_MS = 60000;
let balanceInterval;
let btcPrice = 0;
let spendableBalanceSats = null;
let seenIncomingTransferIds = null;
let receiveTimer = null;
let pendingProtocolPayment = null;
let walletEventUnsubscribe = null;
let walletRefreshTimer = null;

async function getClientWallet() {
    await clientWalletModule;
    if (!window.clientWallet) throw new Error('Wallet SDK failed to load');
    return window.clientWallet;
}

// Fetch BTC/USD price
async function fetchPrice() {
    try {
        const res = await fetch('https://mempool.space/api/v1/prices');
        const data = await res.json();
        btcPrice = data.USD;
    } catch(e) {}
}
fetchPrice();
setInterval(fetchPrice, 60000);

function formatBtc(amount) {
    return '₿ ' + Number(amount).toLocaleString('en-US').replace(/,/g, '\u2009');
}

function formatBitcoinUnit(amount) {
    return formatBtc(amount);
}

function formatUsd(sats) {
    if (!btcPrice) return '';
    return '$' + (sats / 1e8 * btcPrice).toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
}

function renderQr(text, target, size = 320, withLogo = false) {
    target.innerHTML = '';
    QrCode.render({
        text,
        radius: 0.5,
        ecLevel: 'H',
        fill: '#000',
        background: '#fff',
        quiet: 2,
        size
    }, target);
    if (!withLogo) return;
    const canvas = target.querySelector('canvas');
    const ctx = canvas.getContext('2d');
    const cx = canvas.width / 2, cy = canvas.height / 2, r = Math.round(size * 0.113);
    ctx.beginPath();
    ctx.arc(cx, cy, r, 0, Math.PI * 2);
    ctx.fillStyle = '#fff';
    ctx.fill();
    ctx.font = `bold ${Math.round(size * 0.16)}px system-ui`;
    ctx.fillStyle = '#000';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    ctx.fillText('₿', cx, cy + 2);
}

function renderQrWithLogo(text, target, size = 320) {
    renderQr(text, target, size, true);
}

function timeAgo(dateStr) {
    const seconds = Math.floor((Date.now() - new Date(dateStr).getTime()) / 1000);
    if (seconds < 60) return 'just now';
    const minutes = Math.floor(seconds / 60);
    if (minutes < 60) return `${minutes} min ago`;
    const hours = Math.floor(minutes / 60);
    if (hours < 24) return `${hours} hr ago`;
    const days = Math.floor(hours / 24);
    if (days < 30) return `${days} days ago`;
    const months = Math.floor(days / 30);
    return `${months} months ago`;
}

function getSeenIncomingTransferIds() {
    try { return JSON.parse(localStorage.getItem(SEEN_INCOMING_TRANSFERS_KEY) || '[]'); } catch { return []; }
}

function saveSeenIncomingTransferIds(ids) {
    localStorage.setItem(SEEN_INCOMING_TRANSFERS_KEY, JSON.stringify([...ids].slice(-80)));
}

// Auth
async function login() {
    const mnemonic = $mnemonic.value.trim();
    if (!mnemonic) return false;
    $loginStatus.textContent = 'Unlocking wallet...';
    try {
        const wallet = await getClientWallet();
        await wallet.initialize(mnemonic);
        showWallet();
    } catch(e) { $loginStatus.textContent = uiError(e, 'Could not unlock wallet'); }
    return false;
}

function showLogin(message = '') {
    $boot.hidden = true;
    $wallet.hidden = true;
    $login.hidden = false;
    if (message) $loginStatus.textContent = uiError(message, 'Could not unlock wallet');
}

async function createWallet() {
    $loginStatus.textContent = 'Creating wallet...';
    try {
        const wallet = await getClientWallet();
        const data = await wallet.createWallet();
        $mnemonic.value = data.mnemonic;
        $loginStatus.textContent = 'Wallet created locally. Save the phrase in the field above.';
        showWallet();
    } catch(e) { $loginStatus.textContent = uiError(e, 'Could not create wallet'); }
}

function showWallet() {
    $boot.hidden = true;
    $login.hidden = true;
    $wallet.hidden = false;
    refreshWalletData();
    setupWalletLiveUpdates();
    openPendingProtocolPayment();
}

function refreshWalletData() {
    fetchBalance();
    fetchHistory();
}

function scheduleWalletRefresh() {
    if (walletRefreshTimer) return;
    walletRefreshTimer = setTimeout(() => {
        walletRefreshTimer = null;
        refreshWalletData();
    }, WALLET_EVENT_REFRESH_DELAY_MS);
}

function handleWalletEvent(event) {
    if (event.type === 'stream_connected') {
        console.debug('Spark stream connected');
        return;
    }
    if (event.type === 'stream_reconnecting') {
        console.debug('Spark stream reconnecting', event);
        return;
    }
    if (event.type === 'stream_disconnected') {
        console.warn('Spark stream disconnected', event.reason);
        return;
    }
    scheduleWalletRefresh();
}

async function setupWalletLiveUpdates() {
    if (walletEventUnsubscribe) walletEventUnsubscribe();
    walletEventUnsubscribe = null;
    if (balanceInterval) clearInterval(balanceInterval);
    balanceInterval = setInterval(refreshWalletData, WALLET_FALLBACK_POLL_MS);
    try {
        const wallet = await getClientWallet();
        walletEventUnsubscribe = wallet.subscribeEvents(handleWalletEvent);
    } catch(e) {
        console.warn('Spark event subscription unavailable', e);
    }
}

// Balance
async function fetchBalance() {
    try {
        const wallet = await getClientWallet();
        const data = await wallet.getBalance();
        spendableBalanceSats = Number(data.available);
        $balance.textContent = formatBtc(data.available);
        $balanceUsd.textContent = formatUsd(data.available);
    } catch(e) {
        spendableBalanceSats = null;
        $balance.textContent = '₿ ---';
        $balanceUsd.textContent = '';
    }
}

function isCrypticPaymentString(value) {
    const text = String(value || '').trim().toLowerCase();
    return text.length > 80 || text.startsWith('lnbc') || text.startsWith('lntb') || text.startsWith('lno1') || text.startsWith('spark');
}

function isReadableSavedRecipient(value) {
    const text = String(value || '').trim();
    return !!text && text.length <= 120 && !isCrypticPaymentString(text);
}

// Recipients
function getRecipients() {
    let raw = [];
    try { raw = JSON.parse(localStorage.getItem('recipients') || '[]'); } catch {}
    const readable = raw.filter(isReadableSavedRecipient);
    if (readable.length !== raw.length) {
        localStorage.setItem('recipients', JSON.stringify(readable.slice(0, 10)));
    }
    return readable;
}

function saveRecipient(addr) {
    if (!isReadableSavedRecipient(addr)) return;
    let list = getRecipients().filter(r => r !== addr);
    list.unshift(addr);
    localStorage.setItem('recipients', JSON.stringify(list.slice(0, 10)));
}

let pickingSuggestion = false;

function updateSuggestions() {
    renderSuggestions();
}

function appendSuggestionHeading(text) {
    const heading = document.createElement('div');
    heading.className = 'suggestion-heading';
    heading.textContent = text;
    $suggestions.appendChild(heading);
}

function renderSuggestions(q = $sendAddress.value.trim().toLowerCase()) {
    const all = getRecipients();
    const matches = q ? all.filter(r => r.toLowerCase().includes(q)) : all;
    $suggestions.replaceChildren();
    const recipientMatches = matches.slice(0, 5);
    if (recipientMatches.length) appendSuggestionHeading('Recent');
    recipientMatches.forEach(recipient => {
        const button = document.createElement('button');
        button.type = 'button';
        button.textContent = recipient;
        bindSuggestionPick(button, () => pickRecipient(recipient));
        $suggestions.appendChild(button);
    });
    $suggestions.hidden = document.activeElement !== $sendAddress || $suggestions.children.length === 0;
}

function bindSuggestionPick(button, pick) {
    const run = (event) => {
        event.preventDefault();
        event.stopPropagation();
        if (button.dataset.picked === '1') return;
        button.dataset.picked = '1';
        pickingSuggestion = true;
        pick();
        setTimeout(() => { pickingSuggestion = false; }, 0);
    };
    button.addEventListener('pointerdown', run);
    button.addEventListener('touchstart', run, { passive: false });
    button.addEventListener('mousedown', run);
    button.addEventListener('click', run);
}

function pickRecipient(addr) {
    $sendAddress.value = addr;
    $suggestions.hidden = true;
    sendNext();
}

function hideSuggestionsSoon() {
    setTimeout(() => {
        if (!pickingSuggestion) $suggestions.hidden = true;
    }, 180);
}

// Send
function focusSendAddress() {
    requestAnimationFrame(() => {
        $sendAddress.focus({ preventScroll: true });
        const end = $sendAddress.value.length;
        try { $sendAddress.setSelectionRange(end, end); } catch {}
    });
}

function openSend(prefillAddress = '', onboardingRoomId = null) {
    currentOnboardingRoomId = onboardingRoomId;
    $send.hidden = false;
    $sendStep1.hidden = !!prefillAddress;
    $sendStep2.hidden = !prefillAddress;
    $sendingScreen.hidden = true;
    $scanScreen.hidden = true;
    $sendStatus1.textContent = '';
    amountStr = '';
    amountInUsd = false;
    amountSats = 0;
    $sendAddress.value = prefillAddress;
    $suggestions.replaceChildren();
    $suggestions.hidden = true;
    $numpadDot.hidden = true;
    setSlideText('Slide to send');
    resetAmountFeedback();
    $sendStatus2.textContent = prefillAddress ? 'Choose amount' : '';
    updateAmountDisplay();
    resetSlideSend();
}
function closeSend() { $send.hidden = true; currentOnboardingRoomId = null; stopScanner(); resetSlideSend(); }

let amountStr = '';
let amountInUsd = false;
let amountSats = 0;
let currentOnboardingRoomId = null;
let slideActive = false;
let slideStartX = 0;
let slideProgress = 0;
let slideSending = false;

const MAX_SATS_DIGITS = 10;
const MAX_USD_CENTS_DIGITS = 9;
const SLIDE_SEND_THRESHOLD = 0.82;

function setSlideText(text) {
    const label = $slideSend.querySelector('.slide-send-text');
    if (label) label.textContent = text;
}

function slideSendMaxX() {
    return Math.max(0, $slideSend.clientWidth - $slideSendKnob.offsetWidth - 8);
}

function setSlideSendProgress(progress) {
    slideProgress = Math.max(0, Math.min(1, progress));
    $slideSendFill.style.width = `${slideProgress * 100}%`;
    $slideSendKnob.style.transform = `translateX(${slideProgress * slideSendMaxX()}px)`;
}

function resetSlideSend() {
    slideActive = false;
    slideSending = false;
    $slideSend.classList.remove('dragging', 'complete');
    setSlideSendProgress(0);
}

function resetAmountFeedback() {
    $amountMain.classList.remove('is-shaking');
    $sendStatus2.textContent = '';
}

function startSlideSend(clientX, pointerId = null) {
    if (slideSending) return;
    slideActive = true;
    slideStartX = clientX - slideProgress * slideSendMaxX();
    $slideSend.classList.add('dragging');
    if (pointerId !== null) $slideSend.setPointerCapture(pointerId);
}

function moveSlideSend(clientX) {
    if (!slideActive || slideSending) return;
    setSlideSendProgress((clientX - slideStartX) / Math.max(1, slideSendMaxX()));
}

function completeSlideSend() {
    if (slideSending) return;
    if (exceedsSpendableBalance(getSendSats())) {
        $sendStatus2.textContent = 'Not enough balance';
        shakeAmount();
        setSlideSendProgress(0);
        return;
    }
    slideActive = false;
    slideSending = true;
    $slideSend.classList.remove('dragging');
    $slideSend.classList.add('complete');
    setSlideSendProgress(1);
    send();
}

function finishSlideSend(pointerId = null) {
    if (!slideActive || slideSending) return;
    slideActive = false;
    $slideSend.classList.remove('dragging');
    if (pointerId !== null && $slideSend.hasPointerCapture(pointerId)) {
        $slideSend.releasePointerCapture(pointerId);
    }
    if (slideProgress >= SLIDE_SEND_THRESHOLD) {
        completeSlideSend();
    } else {
        setSlideSendProgress(0);
    }
}

function numpad(key) {
    if (key === 'del') {
        if ((parseInt(amountStr) || 0) === 0) {
            shakeAmount();
            return;
        }
        amountStr = amountStr.slice(0, -1);
    } else if (key === '.') {
        return;
    } else {
        if (amountInUsd) {
            if (amountStr.length >= MAX_USD_CENTS_DIGITS) return;
        } else if (amountStr.length >= MAX_SATS_DIGITS) {
            return;
        }
        const nextAmountStr = amountStr + key;
        const nextAmountSats = satsFromAmountInput(nextAmountStr);
        if (exceedsSpendableBalance(nextAmountSats)) {
            shakeAmount();
            return;
        }
        amountStr = nextAmountStr;
    }
    syncAmountSatsFromInput();
    updateAmountDisplay();
}

function toggleCurrency() {
    if (!btcPrice) return;
    amountInUsd = !amountInUsd;
    if (amountInUsd) {
        amountStr = formatUsdCentsEntryFromSats(amountSats);
    } else {
        amountStr = amountSats ? String(amountSats) : '';
    }
    $numpadDot.hidden = true;
    updateAmountDisplay();
}

function getSendSats() {
    return amountSats;
}

function satsFromAmountInput(value) {
    if (amountInUsd) {
        const cents = parseInt(value) || 0;
        return btcPrice ? Math.round(cents / 100 / btcPrice * 1e8) : 0;
    }
    return parseInt(value) || 0;
}

function syncAmountSatsFromInput() {
    amountSats = satsFromAmountInput(amountStr);
}

function exceedsSpendableBalance(sats) {
    return spendableBalanceSats !== null && sats > spendableBalanceSats;
}

function shakeAmount() {
    $amountMain.classList.remove('is-shaking');
    void $amountMain.offsetWidth;
    $amountMain.classList.add('is-shaking');
}

function updateAmountDisplay() {
    if (amountInUsd) {
        $amountMain.textContent = formatCurrencyCentsInput(amountStr, 'USD');
        $amountSub.textContent = formatBtc(amountSats);
    } else {
        $amountMain.textContent = formatBtc(amountSats);
        $amountSub.textContent = formatUsd(amountSats) || '$0.00';
    }
}

function formatUsdCentsInput(value) {
    return formatCurrencyCentsInput(value, 'USD');
}

function formatCurrencyCentsInput(value, currency = 'USD') {
    const cents = parseInt(value) || 0;
    return new Intl.NumberFormat('en-US', { style: 'currency', currency, minimumFractionDigits: 2, maximumFractionDigits: 2 }).format(cents / 100);
}

function formatUsdCentsEntryFromSats(sats) {
    if (!sats || !btcPrice) return '';
    const cents = Math.round(sats / 1e8 * btcPrice * 100);
    return cents ? String(cents) : '';
}

async function sendNext() {
    // A pasted payment URI or bare Glass Coins address is taken as typed.
    const address = normalizeScannedPayment($sendAddress.value).value || $sendAddress.value.trim();
    $sendAddress.value = address;
    if (!address) {
        $sendStatus1.textContent = 'Enter a payment request';
        focusSendAddress();
        return;
    }
    $suggestions.hidden = true;
    if (address.startsWith('lno1')) {
        $sendStatus1.textContent = 'BOLT12 offers not supported. Use a BOLT11 invoice (starts with lnbc).';
        focusSendAddress();
        return;
    }
    // Invoices with embedded amounts skip the amount screen
    const isInvoice = address.toLowerCase().startsWith('lnbc') || address.toLowerCase().startsWith('lntb') || /^[0-9a-f]{64}$/i.test(address);
    if (isInvoice) {
        if (lightningInvoiceHasAmount(address)) {
            send();
            return;
        }
        amountStr = '';
        amountInUsd = false;
        amountSats = 0;
        resetAmountFeedback();
        $numpadDot.hidden = true;
        setSlideText('Slide to send');
        updateAmountDisplay();
        $sendStep1.hidden = true;
        $sendStep2.hidden = false;
        return;
    }
    $sendStatus1.textContent = 'Enter a payment request';
    renderSuggestions(address.toLowerCase());
    focusSendAddress();
}

function lightningInvoiceHasAmount(invoice) {
    return /^ln(?:bc|tb|bcrt)\d+[munp]?1/i.test(String(invoice || '').trim());
}

function sendBack() {
    $sendStep2.hidden = true;
    $sendStep1.hidden = false;
    resetSlideSend();
}

// QR Scanner
let scanStream = null;
let scanInterval = null;
let scanBusy = false;
let scanCanvas = null;

async function getScannerStream() {
    try {
        return await navigator.mediaDevices.getUserMedia({ video: { facingMode: { ideal: 'environment' } }, audio: false });
    } catch {
        return navigator.mediaDevices.getUserMedia({ video: true, audio: false });
    }
}

function detectQrCodes() {
    if (!$video.videoWidth || !$video.videoHeight) return [];
    if (!scanCanvas) scanCanvas = document.createElement('canvas');
    if (scanCanvas.width !== $video.videoWidth || scanCanvas.height !== $video.videoHeight) {
        scanCanvas.width = $video.videoWidth;
        scanCanvas.height = $video.videoHeight;
    }
    const ctx = scanCanvas.getContext('2d', { willReadFrequently: true });
    ctx.drawImage($video, 0, 0, scanCanvas.width, scanCanvas.height);
    const frame = ctx.getImageData(0, 0, scanCanvas.width, scanCanvas.height);
    const code = window.jsQR(frame.data, frame.width, frame.height, { inversionAttempts: 'attemptBoth' });
    return code ? [{ rawValue: code.data }] : [];
}

function normalizeScannedPayment(value) {
    const raw = String(value || '').trim();
    if (!raw) return { value: '' };
    if (raw.toLowerCase().startsWith('lightning:')) {
        return { value: raw.replace(/^lightning:/i, '').trim() };
    }
    if (!raw.toLowerCase().startsWith('bitcoin:')) {
        return { value: raw };
    }

    const payload = raw.replace(/^bitcoin:/i, '');
    const [address, query = ''] = payload.split('?');
    const params = new URLSearchParams(query);
    let lightning = '';
    for (const [key, paramValue] of params.entries()) {
        if (key.toLowerCase() === 'lightning') {
            lightning = paramValue;
            break;
        }
    }
    if (lightning) return { value: lightning.trim() };
    if (address.trim()) return { value: address.trim() };
    return { value: '' };
}

function bitcoinProtocolPayload() {
    const params = new URLSearchParams(location.search);
    const payload = params.get('bitcoin');
    if (!payload) return null;
    try {
        return decodeURIComponent(payload);
    } catch {
        return payload;
    }
}

function clearBitcoinProtocolPayload() {
    const url = new URL(location.href);
    if (!url.searchParams.has('bitcoin')) return;
    url.searchParams.delete('bitcoin');
    history.replaceState(null, '', `${url.pathname}${url.search}${url.hash}`);
}

function registerBitcoinProtocolHandler() {
    if (!navigator.registerProtocolHandler || location.protocol !== 'https:') return;
    try {
        const handlerUrl = `${location.origin}${location.pathname}?bitcoin=%s`;
        navigator.registerProtocolHandler('bitcoin', handlerUrl);
    } catch {}
}

function openPendingProtocolPayment() {
    if (!pendingProtocolPayment) return;
    const payment = normalizeScannedPayment(pendingProtocolPayment);
    pendingProtocolPayment = null;
    clearBitcoinProtocolPayload();
    if (payment.error) {
        openSend();
        $sendStatus1.textContent = uiError(payment.error, 'Could not open payment');
        return;
    }
    if (!payment.value) return;
    openSend(payment.value);
    sendNext();
}

async function openScanner() {
    $sendStep1.hidden = true;
    $scanScreen.hidden = false;
    $scanStatus.textContent = 'Preparing scanner...';
    try {
        await clientWalletModule; // the wallet bundle also sets window.jsQR
        $scanStatus.textContent = 'Opening camera...';
        scanStream = await getScannerStream();
        $video.srcObject = scanStream;
        await $video.play();
        $scanStatus.textContent = 'Point camera at QR code';
        scanInterval = setInterval(async () => {
            if (scanBusy || $video.readyState < 2) return;
            scanBusy = true;
            console.log('scannign')
            try {
                const codes = detectQrCodes();
                if (codes.length > 0) {
                    const value = codes[0].rawValue;
                    const payment = normalizeScannedPayment(value);
                    stopScanner();
                    $scanScreen.hidden = true;
                    $sendStep1.hidden = false;
                    if (payment.error) {
                        $sendStatus1.textContent = uiError(payment.error, 'Could not open payment');
                        return;
                    }
                    $sendAddress.value = payment.value;
                    sendNext();
                }
            } catch(e) {
                console.error(e);
                $scanStatus.textContent = 'Scanner warming up...';
            } finally {
                scanBusy = false;
            }
        }, 300);
    } catch(e) {
        console.error(e);
        $scanScreen.hidden = true;
        $sendStep1.hidden = false;
        $sendStatus1.textContent = e.name === 'NotAllowedError' ? 'Camera permission denied' : 'QR scanner not available';
    }
}

function closeScanner() {
    stopScanner();
    $scanScreen.hidden = true;
    $sendStep1.hidden = false;
}

function stopScanner() {
    if (scanInterval) { clearInterval(scanInterval); scanInterval = null; }
    scanBusy = false;
    if (scanStream) { scanStream.getTracks().forEach(t => t.stop()); scanStream = null; }
    $video.srcObject = null;
}

async function send() {
    const address = $sendAddress.value.trim();
    if (!address) return;
    const amount = getSendSats();
    $sendStep1.hidden = true;
    $sendStep2.hidden = true;
    $sendingScreen.hidden = false;
    $sendingScreen.innerHTML = '<div class="pulse"></div><div class="label">Sending...</div>';
    try {
        const wallet = await getClientWallet();
        const data = await wallet.payLightningInvoice({
            invoice: address,
            max_fee_sats: LIGHTNING_MAX_FEE_SATS,
            amount_sats: amount || undefined,
            prefer_spark: !!currentOnboardingRoomId,
        });
        if (currentOnboardingRoomId) {
            await fetch(`${API}/api/onboard/paid`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({
                    room_id: currentOnboardingRoomId,
                    transfer_id: data.id,
                    status: data.status,
                    amount_sats: amount || undefined,
                }),
            }).catch(() => {});
        }
        $sendingScreen.innerHTML = '<svg class="sent-icon" aria-hidden="true" focusable="false"><use href="#sent-success"></use></svg><div class="sent">Sent!</div>';
        saveRecipient(address);
        fetchBalance();
        fetchHistory();
        setTimeout(closeSend, 1500);
    } catch(e) {
        $sendingScreen.hidden = true;
        $sendStep2.hidden = false;
        $sendStatus2.textContent = uiError(e, 'Could not send payment');
        resetSlideSend();
    }
}

// QR onboarding
let onboardingWs = null;
let onboardingRoomId = '';
let onboardingSecret = '';
let onboardingQrUrl = '';
let receiverWs = null;

function onboardWsUrl(roomId) {
    const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
    return `${protocol}//${location.host}/api/onboard/ws?room_id=${encodeURIComponent(roomId)}`;
}

function connectOnboardingWs(role, roomId, secret, onMessage) {
    const ws = new WebSocket(onboardWsUrl(roomId));
    ws.onopen = () => {
        ws.send(JSON.stringify({ type: 'join', role, room_id: roomId, secret }));
    };
    ws.onmessage = (event) => {
        let data;
        try { data = JSON.parse(event.data); } catch { return; }
        Promise.resolve(onMessage(data)).catch((err) => onMessage({ type: 'error', error: err.message }));
    };
    ws.onerror = () => onMessage({ type: 'error', error: 'Connection failed' });
    ws.onclose = () => onMessage({ type: 'closed' });
    return ws;
}

async function openOnboard() {
    closeSend();
    closeRequest();
    stopScanner();
    $onboard.hidden = false;
    $onboardHero.hidden = false;
    $onboardQr.hidden = true;
    $onboardShowQr.hidden = true;
    $onboardShare.hidden = true;
    $onboardStatus.textContent = 'Preparing...';
    $onboardQrStatus.textContent = 'Waiting for scan';
    $onboardQrCode.innerHTML = '';

    try {
        const res = await fetch(`${API}/api/onboard/rooms`, { method: 'POST' });
        const data = await res.json();
        if (data.error) { $onboardStatus.textContent = uiError(data.error, 'Could not create invite'); return; }
        onboardingRoomId = data.room_id;
        onboardingSecret = data.secret;
        onboardingQrUrl = `${location.origin}/?onboard=${encodeURIComponent(onboardingRoomId)}#${encodeURIComponent(onboardingSecret)}`;
        onboardingWs = connectOnboardingWs('sender', onboardingRoomId, onboardingSecret, handleSenderOnboardingMessage);
        showOnboardQr();
    } catch(e) {
        $onboardStatus.textContent = uiError(e, 'Could not create invite');
    }
}

function closeOnboard() {
    $onboard.hidden = true;
    if (onboardingWs) onboardingWs.close();
    onboardingWs = null;
    onboardingRoomId = '';
    onboardingSecret = '';
    onboardingQrUrl = '';
}

function showOnboardQr() {
    if (!onboardingQrUrl) {
        $onboardStatus.textContent = 'Preparing...';
        return;
    }
    $onboardHero.hidden = true;
    $onboardQr.hidden = false;
    $onboardShowQr.hidden = true;
    $onboardShare.hidden = false;
    $onboardQrStatus.textContent = 'Waiting for scan';
    renderQrWithLogo(onboardingQrUrl, $onboardQrCode, 300);
}

async function shareOnboardLink() {
    if (!onboardingQrUrl) return;
    try {
        if (navigator.share) {
            await navigator.share({ url: onboardingQrUrl });
            $onboardQrStatus.textContent = 'URL shared';
        } else {
            await navigator.clipboard.writeText(onboardingQrUrl);
            $onboardQrStatus.textContent = 'URL copied';
        }
    } catch(e) {
        if (e.name !== 'AbortError') {
            $onboardQrStatus.textContent = uiError(e, 'Could not share link');
        }
    }
}

function handleSenderOnboardingMessage(data) {
    if (data.type === 'joined') {
        $onboardQrStatus.textContent = 'Waiting for scan';
    } else if (data.type === 'receiver_ready') {
        const invoice = data.invoice;
        const roomId = data.room_id;
        closeOnboard();
        openSend(invoice, roomId);
    } else if (data.type === 'error') {
        $onboardStatus.textContent = uiError(data.error, 'Onboarding failed');
        $onboardQrStatus.textContent = uiError(data.error, 'Onboarding failed');
    }
}

function getOnboardInvite() {
    const params = new URLSearchParams(location.search);
    const roomId = params.get('onboard');
    const secret = location.hash ? decodeURIComponent(location.hash.slice(1)) : '';
    return roomId && secret ? { roomId, secret } : null;
}

let receiverOnboardingInvite = null;

function startReceiverOnboarding(invite) {
    receiverOnboardingInvite = invite;
    $boot.hidden = true;
    $login.hidden = true;
    $wallet.hidden = true;
    $onboardReceiver.hidden = false;
    $receiverOpenWallet.hidden = true;
    $receiverStatus.textContent = 'Connecting...';
    receiverWs = connectOnboardingWs('receiver', invite.roomId, invite.secret, handleReceiverOnboardingMessage);
}

async function handleReceiverOnboardingMessage(data) {
    if (data.type === 'joined') {
        $receiverStatus.textContent = 'Creating wallet...';
        try {
            const wallet = await getClientWallet();
            const created = await wallet.createWallet();
            const invoice = await wallet.createLightningInvoice({
                amount_sats: 0,
                memo: 'Welcome to Bitcoin App',
                include_spark: true,
            });
            receiverWs?.send(JSON.stringify({
                type: 'receiver_ready',
                room_id: receiverOnboardingInvite?.roomId,
                invoice: invoice.encoded_invoice,
            }));
            $receiverStatus.textContent = 'Wallet saved. Waiting for payment';
        } catch(e) {
            $receiverStatus.textContent = uiError(e, 'Could not create wallet');
        }
    } else if (data.type === 'wallet_ready') {
        $receiverStatus.textContent = 'Wallet saved. Waiting for payment';
    } else if (data.type === 'paid') {
        $receiverStatus.textContent = 'Paid!';
        $receiverOpenWallet.hidden = false;
    } else if (data.type === 'error') {
        $receiverStatus.textContent = uiError(data.error, 'Onboarding failed');
    }
}

function finishReceiverOnboarding() {
    if (receiverWs) receiverWs.close();
    receiverWs = null;
    receiverOnboardingInvite = null;
    history.replaceState(null, '', location.pathname);
    $onboardReceiver.hidden = true;
    showWallet();
}

// Request
let currentInvoice = '';
let currentRequestUri = '';
async function openRequest() {
    $request.hidden = false;
    $qrCode.innerHTML = '';
    $requestShare.hidden = true;
    $requestStatus.textContent = 'Creating invoice...';
    try {
        const wallet = await getClientWallet();
        const [data, onchainAddress] = await Promise.all([
            wallet.createLightningInvoice({ amount_sats: 0, memo: '' }),
            wallet.getStaticDepositAddress(),
        ]);
        currentInvoice = data.encoded_invoice;
        currentRequestUri = `bitcoin:${onchainAddress}?lightning=${encodeURIComponent(currentInvoice)}`;
        renderQrWithLogo(currentRequestUri, $qrCode, 320);
        $requestStatus.textContent = 'Tap to copy';
        $requestShare.hidden = false;
    } catch(e) { $requestStatus.textContent = uiError(e, 'Could not create invoice'); }
}
function closeRequest() {
    $request.hidden = true;
    $requestShare.hidden = true;
    currentRequestUri = '';
}

function copyAddress() {
    navigator.clipboard.writeText(currentRequestUri);
    $requestStatus.textContent = 'Copied!';
    setTimeout(() => { $requestStatus.textContent = 'Tap to copy'; }, 2000);
}

async function shareRequest() {
    if (!currentRequestUri) return;
    try {
        if (navigator.share) {
            await navigator.share({ text: currentRequestUri });
            $requestStatus.textContent = 'Shared';
        } else {
            await navigator.clipboard.writeText(currentRequestUri);
            $requestStatus.textContent = 'Copied';
        }
    } catch(e) {
        if (e.name !== 'AbortError') {
            $requestStatus.textContent = uiError(e, 'Could not share request');
        }
    }
}

// History
function escapeHtml(value) {
    return String(value)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
}

function uiError(error, fallback = 'Something went wrong') {
    const raw = typeof error === 'string' ? error : error?.message;
    const text = String(raw || fallback || 'Something went wrong');
    if (/amountSats|amountMSats|maxFeeSats|feeSats|satoshis?|\bsats\b/i.test(text)) {
        return fallback;
    }
    return text;
}

function readableHistoryRecipient(tx) {
    if (!tx.recipient || isCrypticPaymentString(tx.recipient)) return '';
    return String(tx.recipient).trim();
}

function historyDescription(tx) {
    if (tx.type === 'ONCHAIN_DEPOSIT' && tx.status === 'PENDING') return 'Usually ready in 10-30 min';
    if (tx.memo && !isCrypticPaymentString(tx.memo)) return tx.memo;
    return '';
}

function historyLabel(tx) {
    if (tx.type === 'ONCHAIN_DEPOSIT' && tx.status === 'PENDING') return 'Pending deposit';
    if (tx.status === 'PENDING') return 'Pending';
    const recipient = readableHistoryRecipient(tx);
    if (recipient) {
        if (tx.direction === 'INCOMING') return `Received from ${recipient}`;
        return `Paid ${recipient}`;
    }
    return tx.direction === 'INCOMING' ? 'Received' : 'Sent';
}

function receiveTransferId(tx) {
    return tx.id || [tx.type, tx.created, tx.amount, tx.txid].filter(Boolean).join(':');
}

function isReceiveCelebrationCandidate(tx) {
    return tx.direction === 'INCOMING' && tx.status !== 'PENDING' && tx.type !== 'ONCHAIN_DEPOSIT' && Number(tx.amount) > 0;
}

function closeReceive() {
    $receive.hidden = true;
    if (receiveTimer) {
        clearTimeout(receiveTimer);
        receiveTimer = null;
    }
}

function showReceive(tx) {
    if (!$request.hidden) closeRequest();
    $receiveAmount.textContent = formatBtc(tx.amount);
    $receiveUsd.textContent = formatUsd(tx.amount);
    const desc = historyDescription(tx);
    $receiveFrom.textContent = desc ? `from ${desc}` : '';
    $receive.hidden = false;
    if (receiveTimer) clearTimeout(receiveTimer);
    receiveTimer = setTimeout(closeReceive, 3200);
}

function trackReceivedTransfers(transfers) {
    const candidates = transfers.filter(isReceiveCelebrationCandidate);
    if (seenIncomingTransferIds === null) {
        seenIncomingTransferIds = new Set([...getSeenIncomingTransferIds(), ...candidates.map(receiveTransferId)]);
        saveSeenIncomingTransferIds(seenIncomingTransferIds);
        return;
    }

    const fresh = candidates.find(tx => !seenIncomingTransferIds.has(receiveTransferId(tx)));
    for (const tx of candidates) {
        seenIncomingTransferIds.add(receiveTransferId(tx));
    }
    saveSeenIncomingTransferIds(seenIncomingTransferIds);
    if (fresh) showReceive(fresh);
}

async function fetchHistory() {
    try {
        const wallet = await getClientWallet();
        const data = await wallet.getHistory(20);
        trackReceivedTransfers(data.transfers || []);
        if (!data.transfers || !data.transfers.length) {
            $history.innerHTML = '';
            return;
        }
        let html = '<div class="transaction-list__title">Latest Transactions</div><div class="transaction-list">';
        for (const tx of data.transfers) {
            const incoming = tx.direction === 'INCOMING';
            const sign = incoming ? '+' : '-';
            const cls = incoming ? 'incoming' : 'outgoing';
            const label = historyLabel(tx);
            const date = tx.created ? timeAgo(tx.created) : '';
            const desc = historyDescription(tx);
            const descHtml = desc ? `<div class="transaction__memo">${escapeHtml(desc)}</div>` : '';
            html += `<div class="transaction">
                <div class="transaction__main">
                    <div class="transaction__title">${label}</div>
                    ${descHtml}
                    <div class="transaction__date">${date}</div>
                </div>
                <div class="transaction__side">
                    <div class="transaction__amount transaction__amount--${cls}">${sign}${formatBtc(tx.amount)}</div>
                    <div class="transaction__usd">${formatUsd(tx.amount)}</div>
                </div>
            </div>`;
        }
        $history.innerHTML = html + '</div>';
    } catch(e) {}
}

// Check if already logged in
$slideSend.addEventListener('pointerdown', (event) => {
    event.preventDefault();
    startSlideSend(event.clientX, event.pointerId);
});
$slideSend.addEventListener('pointermove', (event) => moveSlideSend(event.clientX));
$slideSend.addEventListener('pointerup', (event) => finishSlideSend(event.pointerId));
$slideSend.addEventListener('pointercancel', (event) => finishSlideSend(event.pointerId));
$slideSend.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' || event.key === ' ') {
        event.preventDefault();
        completeSlideSend();
    }
});

async function boot() {
    registerBitcoinProtocolHandler();
    pendingProtocolPayment = bitcoinProtocolPayload();
    const onboardInvite = getOnboardInvite();
    if (onboardInvite) {
        startReceiverOnboarding(onboardInvite);
        return;
    }
    try {
        const wallet = await getClientWallet();
        const result = await wallet.unlockStored();
        if (result.unlocked) showWallet();
        else showLogin();
    } catch(e) {
        showLogin(uiError(e, 'Could not unlock wallet'));
    }
}

boot();
