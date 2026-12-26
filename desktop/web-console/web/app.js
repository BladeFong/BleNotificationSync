// 浏览器控制台：经 /api 接口操作共享核心，经 /api/events 事件流同步状态与日志。
// 页面本身不缓存业务状态，所有设备信息与日志都按纯文本插入 DOM。

const TOKEN_STORAGE_KEY = 'bleNotificationSync.consoleToken';
const MAX_LOG_ENTRIES = 500;

const isChinese = navigator.language.toLowerCase().startsWith('zh');
document.documentElement.lang = isChinese ? 'zh-CN' : 'en';

const translations = {
    zh: {
        status: '状态:',
        stopped: '未启动',
        running: '运行中',
        paired_devices: '已绑定设备:',
        start: '启动服务',
        stop: '停止服务',
        pair: '扫码绑定',
        pair_hint: '使用手机 APP 扫描下方二维码',
        pair_loading: '设备名: 获取中...',
        device_label: '设备名',
        fetch_failed: '获取失败',
        fetch_device_info_failed: '获取设备信息失败',
        device_info_invalid: '设备信息不完整',
        showing_pair_qr: '显示绑定二维码',
        qr_failed: '生成绑定二维码失败',
        no_devices: '暂无绑定设备',
        remove_title: '移除设备',
        device_removed: '已移除设备',
        remove_failed: '移除失败',
        start_failed: '启动失败',
        stop_failed: '停止失败',
        close: '关闭',
        load_devices_failed: '获取已绑定设备失败',
        token_missing: '未找到访问令牌：请从托盘菜单选择「打开控制台」后再进入本页面。',
        unauthorized: '访问令牌无效或已过期：请从托盘菜单重新打开控制台。',
        events_closed: '事件连接已断开：请从托盘菜单重新打开控制台，或刷新页面重试。',
        events_reconnecting: '事件连接已断开，正在尝试重连...',
        events_reconnected: '事件连接已恢复',
        network_error: '网络请求失败',
        logs: '运行日志',
    },
    en: {
        status: 'Status:',
        stopped: 'Stopped',
        running: 'Running',
        paired_devices: 'Paired devices:',
        start: 'Start service',
        stop: 'Stop service',
        pair: 'Pair device',
        pair_hint: 'Scan the QR code with the phone app',
        pair_loading: 'Device: Loading...',
        device_label: 'Device',
        fetch_failed: 'Failed',
        fetch_device_info_failed: 'Failed to get device info',
        device_info_invalid: 'Incomplete device info',
        showing_pair_qr: 'Showing pairing QR code',
        qr_failed: 'Failed to generate QR code',
        no_devices: 'No paired devices',
        remove_title: 'Remove device',
        device_removed: 'Device removed',
        remove_failed: 'Failed to remove',
        start_failed: 'Start failed',
        stop_failed: 'Stop failed',
        close: 'Close',
        load_devices_failed: 'Failed to load paired devices',
        token_missing: 'Missing access token: open the console from the tray menu.',
        unauthorized: 'Access token is invalid or expired: reopen the console from the tray menu.',
        events_closed: 'Event connection closed: reopen the console from the tray menu, or refresh the page.',
        events_reconnecting: 'Event connection closed, reconnecting...',
        events_reconnected: 'Event connection restored',
        network_error: 'Network request failed',
        logs: 'Runtime log',
    },
};
const t = isChinese ? translations.zh : translations.en;

// DOM 元素
const statusEl = document.getElementById('status');
const startBtn = document.getElementById('startBtn');
const stopBtn = document.getElementById('stopBtn');
const pairBtn = document.getElementById('pairBtn');
const logBox = document.getElementById('logBox');
const deviceList = document.getElementById('deviceList');
const deviceCount = document.getElementById('deviceCount');
const pairDialog = document.getElementById('pairDialog');
const pcNameDisplay = document.getElementById('pcNameDisplay');
const qrContainer = document.getElementById('qrContainer');
const closePairBtn = document.getElementById('closePairBtn');

let token = '';
let isRunning = false;
let eventSource = null;
let connectionState = 'idle';
let unauthorizedReported = false;

// ── 接口请求 ──

class ApiError extends Error {
    constructor(message, status) {
        super(message);
        this.name = 'ApiError';
        this.status = status;
    }
}

function errorMessage(error) {
    return error instanceof Error ? error.message : String(error);
}

async function apiRequest(path, options = {}) {
    const headers = new Headers(options.headers ?? {});
    headers.set('Authorization', `Bearer ${token}`);
    let body;
    if (options.body !== undefined) {
        headers.set('Content-Type', 'application/json');
        body = JSON.stringify(options.body);
    }

    let response;
    try {
        response = await fetch(path, {
            method: options.method ?? 'GET',
            headers,
            body,
        });
    } catch (error) {
        throw new ApiError(`${t.network_error}: ${errorMessage(error)}`, 0);
    }

    let text = '';
    try {
        text = await response.text();
    } catch (error) {
        throw new ApiError(`${t.network_error}: ${errorMessage(error)}`, response.status);
    }
    let payload = null;
    if (text) {
        try {
            payload = JSON.parse(text);
        } catch {
            payload = null;
        }
    }

    if (!response.ok) {
        if (response.status === 401) {
            throw new ApiError(t.unauthorized, 401);
        }
        const message = payload && typeof payload.error === 'string'
            ? payload.error
            : `${response.status} ${response.statusText}`.trim();
        throw new ApiError(message, response.status);
    }
    return payload;
}

function reportError(prefix, error) {
    if (error instanceof ApiError && error.status === 401) {
        if (!unauthorizedReported) {
            unauthorizedReported = true;
            addLog(t.unauthorized);
        }
        return;
    }
    addLog(`${prefix}: ${errorMessage(error)}`);
}

// ── 页面文案与令牌 ──

function applyTranslations() {
    document.querySelectorAll('[data-i18n]').forEach((element) => {
        const key = element.dataset.i18n;
        if (Object.prototype.hasOwnProperty.call(t, key)) {
            element.textContent = t[key];
        }
    });
    document.querySelectorAll('[data-i18n-aria-label]').forEach((element) => {
        const key = element.dataset.i18nAriaLabel;
        if (Object.prototype.hasOwnProperty.call(t, key)) {
            element.setAttribute('aria-label', t[key]);
        }
    });
}

function readStoredToken() {
    try {
        return sessionStorage.getItem(TOKEN_STORAGE_KEY) ?? '';
    } catch {
        return '';
    }
}

function storeToken(value) {
    try {
        sessionStorage.setItem(TOKEN_STORAGE_KEY, value);
    } catch {
        // 浏览器禁用存储时仍保留本次页面会话内的令牌，刷新后需重新从托盘菜单打开
    }
}

function resolveToken() {
    const params = new URLSearchParams(window.location.search);
    const fromUrl = params.get('token');
    const resolved = fromUrl?.trim() ? fromUrl.trim() : readStoredToken();
    if (fromUrl !== null) {
        if (resolved) {
            storeToken(resolved);
        }
        // 令牌只用于本次鉴权，从地址栏移除，避免留在历史记录与截图中
        params.delete('token');
        const query = params.toString();
        const cleanedUrl = `${window.location.pathname}${query ? `?${query}` : ''}${window.location.hash}`;
        window.history.replaceState(null, '', cleanedUrl);
    }
    return resolved;
}

// ── 日志 ──

function addLog(message) {
    const entry = document.createElement('div');
    entry.className = 'log-entry';
    const timestamp = document.createElement('span');
    timestamp.className = 'timestamp';
    timestamp.textContent = `[${new Date().toLocaleTimeString()}]`;
    entry.append(timestamp, document.createTextNode(` ${message}`));
    logBox.appendChild(entry);
    while (logBox.childElementCount > MAX_LOG_ENTRIES) {
        logBox.removeChild(logBox.firstElementChild);
    }
    logBox.scrollTop = logBox.scrollHeight;
}

// ── 界面状态 ──

function updateUI() {
    statusEl.textContent = isRunning ? t.running : t.stopped;
    statusEl.classList.toggle('is-running', isRunning);
    const hasToken = Boolean(token);
    startBtn.disabled = !hasToken || isRunning;
    stopBtn.disabled = !hasToken || !isRunning;
    pairBtn.disabled = !hasToken || !isRunning;
}

// ── 服务启停 ──

async function startService() {
    try {
        await apiRequest('/api/service/start', { method: 'POST' });
    } catch (error) {
        reportError(t.start_failed, error);
    }
}

async function stopService() {
    try {
        await apiRequest('/api/service/stop', { method: 'POST' });
    } catch (error) {
        reportError(t.stop_failed, error);
    }
}

// ── 已绑定设备 ──

function createDeviceItem(device) {
    const deviceName = typeof device.device_name === 'string' ? device.device_name : '';
    const packageName = typeof device.package_name === 'string' ? device.package_name : '';
    const deviceId = typeof device.device_id === 'string' ? device.device_id : '';

    const item = document.createElement('div');
    item.className = 'device-item';

    const name = document.createElement('span');
    name.className = 'device-name';
    name.textContent = deviceName;
    name.title = deviceName;

    const pkg = document.createElement('span');
    pkg.className = 'device-pkg';
    pkg.textContent = packageName;
    pkg.title = packageName;

    const removeBtn = document.createElement('button');
    removeBtn.type = 'button';
    removeBtn.className = 'device-remove-btn';
    removeBtn.textContent = '×';
    removeBtn.title = t.remove_title;
    removeBtn.setAttribute('aria-label', `${t.remove_title}: ${deviceName}`);
    removeBtn.addEventListener('click', () => {
        removeDevice(deviceId, packageName, deviceName);
    });

    item.append(name, pkg, removeBtn);
    return item;
}

function renderDevices(devices) {
    deviceCount.textContent = String(devices.length);
    if (devices.length === 0) {
        const empty = document.createElement('span');
        empty.className = 'device-empty';
        empty.textContent = t.no_devices;
        deviceList.replaceChildren(empty);
        return;
    }
    const fragment = document.createDocumentFragment();
    for (const device of devices) {
        fragment.appendChild(createDeviceItem(device));
    }
    deviceList.replaceChildren(fragment);
}

async function refreshDeviceList() {
    try {
        const devices = await apiRequest('/api/devices');
        if (Array.isArray(devices)) {
            renderDevices(devices);
        }
    } catch (error) {
        reportError(t.load_devices_failed, error);
    }
}

async function removeDevice(deviceId, packageName, deviceName) {
    try {
        await apiRequest('/api/devices/remove', {
            method: 'POST',
            body: { device_id: deviceId, package_name: packageName },
        });
        addLog(`${t.device_removed}: ${deviceName}`);
        await refreshDeviceList();
    } catch (error) {
        reportError(t.remove_failed, error);
    }
}

// ── 扫码绑定弹窗 ──

function createSpinner() {
    const spinner = document.createElement('div');
    spinner.className = 'loading-spinner';
    spinner.setAttribute('role', 'status');
    return spinner;
}

function resetPairDialog() {
    pcNameDisplay.textContent = t.pair_loading;
    qrContainer.replaceChildren(createSpinner());
}

function createSvgElement(markup) {
    const doc = new DOMParser().parseFromString(markup, 'image/svg+xml');
    const root = doc.documentElement;
    if (!root || root.nodeName.toLowerCase() !== 'svg' || doc.querySelector('parsererror')) {
        throw new Error(t.qr_failed);
    }
    return document.importNode(root, true);
}

async function openPairDialog() {
    resetPairDialog();
    if (!pairDialog.open) {
        pairDialog.showModal();
    }

    let info;
    try {
        info = await apiRequest('/api/device-info');
    } catch (error) {
        if (pairDialog.open) {
            pcNameDisplay.textContent = `${t.fetch_failed}: ${errorMessage(error)}`;
        }
        reportError(t.fetch_device_info_failed, error);
        return;
    }
    if (!pairDialog.open) {
        return;
    }

    try {
        const name = typeof info?.name === 'string' ? info.name : '';
        const uuid = typeof info?.uuid === 'string' ? info.uuid.trim() : '';
        if (!uuid) {
            throw new Error(t.device_info_invalid);
        }
        if (typeof window.qrcode !== 'function') {
            throw new Error(t.qr_failed);
        }

        pcNameDisplay.textContent = `${t.device_label}: ${name}`;
        const qrContent = `ble://pair?uuid=${uuid}&name=${encodeURIComponent(name)}`;
        const qr = window.qrcode(0, 'M');
        qr.addData(qrContent);
        qr.make();
        const svg = createSvgElement(qr.createSvgTag({ scalable: true }));
        qrContainer.replaceChildren(svg);
        addLog(`${t.showing_pair_qr}: ${name}`);
    } catch (error) {
        if (pairDialog.open) {
            pcNameDisplay.textContent = `${t.fetch_failed}: ${errorMessage(error)}`;
        }
        reportError(t.qr_failed, error);
    }
}

// ── SSE 事件流 ──

function parseSsePayload(event) {
    try {
        return JSON.parse(event.data);
    } catch {
        return undefined;
    }
}

function connectEvents() {
    connectionState = 'connecting';
    eventSource = new EventSource(`/api/events?token=${encodeURIComponent(token)}`);

    eventSource.onopen = () => {
        if (connectionState === 'reconnecting') {
            addLog(t.events_reconnected);
        }
        connectionState = 'open';
        unauthorizedReported = false;
        // 首次建连与重连都在连接建立后拉取一次设备列表，覆盖建连期间漏掉的事件
        refreshDeviceList();
    };

    eventSource.addEventListener('log-message', (event) => {
        const message = parseSsePayload(event);
        if (typeof message === 'string') {
            addLog(message);
        }
    });

    eventSource.addEventListener('ble-status-sync', (event) => {
        const running = parseSsePayload(event);
        if (typeof running === 'boolean') {
            isRunning = running;
            updateUI();
        }
    });

    eventSource.addEventListener('device-registered', () => {
        refreshDeviceList();
    });

    eventSource.onerror = () => {
        if (eventSource.readyState === EventSource.CLOSED) {
            if (connectionState !== 'closed') {
                connectionState = 'closed';
                addLog(t.events_closed);
            }
        } else if (connectionState !== 'reconnecting') {
            connectionState = 'reconnecting';
            addLog(t.events_reconnecting);
        }
    };
}

// ── 初始化 ──

startBtn.addEventListener('click', startService);
stopBtn.addEventListener('click', stopService);
pairBtn.addEventListener('click', openPairDialog);
closePairBtn.addEventListener('click', () => pairDialog.close());
pairDialog.addEventListener('click', (event) => {
    if (event.target === pairDialog) {
        pairDialog.close();
    }
});

function init() {
    applyTranslations();
    token = resolveToken();
    updateUI();
    if (!token) {
        addLog(t.token_missing);
        return;
    }
    connectEvents();
}

init();
