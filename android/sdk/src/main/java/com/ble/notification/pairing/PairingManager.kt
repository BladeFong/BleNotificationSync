package com.ble.notification.pairing

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Rect
import android.graphics.drawable.Drawable
import android.util.DisplayMetrics
import com.ble.notification.ble.BleClient
import java.io.ByteArrayOutputStream
import org.json.JSONObject
import com.ble.notification.ble.ConnectionCallback
import com.ble.notification.protocol.FrameEncoder
import com.ble.notification.qr.QrResult
import com.ble.notification.sdk.SdkError
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

enum class PairingState {
    IDLE, CONNECTING, REGISTERING, PAIRED
}

interface PairingCallback {
    fun onScanSuccess()
    fun onQrResult(mac: String, uuid: String) {}
    fun onConnecting()
    fun onRegistering()
    fun onPaired()
    fun onError(error: SdkError)
}

data class PairedDevice(
    val uuid: String,
    val name: String,
    val appName: String,
    val pairedAt: Long = System.currentTimeMillis()
)

class PairingManager(private val context: Context) {

    companion object {
        private const val ICON_TRANSFER_CHUNK_SIZE = 200
        private const val MAX_ICON_CHUNKS = 255
        private const val MAX_ICON_BYTES = MAX_ICON_CHUNKS * ICON_TRANSFER_CHUNK_SIZE
    }

    var currentState: PairingState = PairingState.IDLE
        private set

    private val _pairedDevicesFlow = MutableStateFlow<List<PairedDevice>>(emptyList())
    val pairedDevicesFlow: StateFlow<List<PairedDevice>> = _pairedDevicesFlow.asStateFlow()

    private val prefs by lazy {
        val masterKey = androidx.security.crypto.MasterKey.Builder(context.applicationContext)
            .setKeyScheme(androidx.security.crypto.MasterKey.KeyScheme.AES256_GCM)
            .build()
        androidx.security.crypto.EncryptedSharedPreferences.create(
            context.applicationContext,
            "ble_notification_pairings",
            masterKey,
            androidx.security.crypto.EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
            androidx.security.crypto.EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM
        )
    }

    init {
        try {
            migrateLegacyPairing()
            refreshPairedDevices()
        } catch (_: Exception) {}
    }

    private fun refreshPairedDevices() {
        val devices = getPairedDevices()
        if (android.os.Looper.myLooper() == android.os.Looper.getMainLooper()) {
            _pairedDevicesFlow.value = devices
        } else {
            android.os.Handler(android.os.Looper.getMainLooper()).post {
                _pairedDevicesFlow.value = devices
            }
        }
    }

    private fun migrateLegacyPairing() {
        val allKeys = prefs.all.keys
        for (key in allKeys) {
            if (key.startsWith("pairing_") && !key.startsWith("pairing_uuid_")) {
                val value = prefs.getString(key, null) ?: continue
                val parts = value.split("|", limit = 5)
                if (parts.size >= 2) {
                    val mac = parts[0]
                    val appName = parts[1]
                    val baseKeyStr = parts.getOrNull(2) ?: ""
                    val deviceName = parts.getOrNull(3) ?: "Legacy Device"
                    val legacyUuid = "legacy_$mac"
                    savePairingInternal(legacyUuid, deviceName, appName, baseKeyStr, System.currentTimeMillis())
                    prefs.edit().remove(key).apply()
                }
            }
        }
    }

    fun startPairing(
        qrResult: QrResult,
        appName: String,
        packageName: String,
        callback: PairingCallback
    ) {
        if (isPaired(qrResult.uuid)) {
            callback.onError(SdkError.AlreadyPaired())
            return
        }

        if (currentState != PairingState.IDLE) {
            currentState = PairingState.IDLE
        }

        callback.onScanSuccess()
        transitionTo(PairingState.CONNECTING, callback)

        val random = ByteArray(32).also { java.security.SecureRandom().nextBytes(it) }

        android.util.Log.d("BleClient", "PairingManager: starting connectWithScan")
        val client = BleClient(context)
        client.connectWithScan(
            callback = object : ConnectionCallback {
                override fun onReady(gatt: android.bluetooth.BluetoothGatt) {
                    transitionTo(PairingState.REGISTERING, callback)

                    Thread {
                        val registerFrame = FrameEncoder.encodeRegister(
                            appName = appName,
                            packageName = packageName,
                            random = random,
                            androidId = getAndroidId(),
                            deviceName = getDeviceName()
                        )
                        android.util.Log.d("BleClient", "REGISTER frame: ${registerFrame.size} bytes")

                        val service = gatt.getService(BleClient.SERVICE_UUID)
                        if (service == null) {
                            android.util.Log.e("Pairing", "Service not found: ${BleClient.SERVICE_UUID}")
                            com.ble.notification.ble.BleClient.disconnectAndClose(gatt)
                            currentState = PairingState.IDLE
                            callback.onError(SdkError.ServiceNotFound())
                            return@Thread
                        }
                        val characteristic = service.getCharacteristic(BleClient.WRITE_CHARACTERISTIC_UUID)
                        if (characteristic == null) {
                            android.util.Log.e("Pairing", "Characteristic not found: ${BleClient.WRITE_CHARACTERISTIC_UUID}")
                            com.ble.notification.ble.BleClient.disconnectAndClose(gatt)
                            currentState = PairingState.IDLE
                            callback.onError(SdkError.ServiceNotFound())
                            return@Thread
                        }

                        var writeOk = false
                        for (retry in 0 until 3) {
                            writeOk = com.ble.notification.ble.BleCompat.writeCharacteristic(gatt, characteristic, registerFrame)
                            if (writeOk) break
                            try { Thread.sleep(50) } catch (_: InterruptedException) {}
                        }
                        android.util.Log.d("BleClient", "writeCharacteristic returned: $writeOk")

                        if (!writeOk) {
                            com.ble.notification.ble.BleClient.disconnectAndClose(gatt)
                            currentState = PairingState.IDLE
                            callback.onError(SdkError.ConnectionFailed("REGISTER frame write failed"))
                            return@Thread
                        }

                        // 稍微等待对端 WinRT 处理完 REGISTER 帧
                        try { Thread.sleep(150) } catch (_: InterruptedException) {}

                        // 同步发送 APP 图标
                        sendAppIcon(gatt, characteristic, packageName)

                        // 安全延时 300ms，确保 WinRT 端异步完成最终帧处理与落库
                        try { Thread.sleep(300) } catch (_: InterruptedException) {}

                        // 优雅断开并释放 GATT
                        com.ble.notification.ble.BleClient.disconnectAndClose(gatt)

                        val baseKey = deriveBaseKey(packageName, random)
                        val deviceName = qrResult.name ?: gatt.device.name ?: "PC Device"
                        android.util.Log.d(
                            "BleClient",
                            "Saving pairing: pc_uuid=${qrResult.uuid} pc_name=$deviceName android_id=${getAndroidId()} phone_device=${getDeviceName()}"
                        )

                        savePairing(qrResult.uuid, deviceName, appName, baseKey)
                        transitionTo(PairingState.PAIRED, callback)
                        callback.onPaired()
                        currentState = PairingState.IDLE
                    }.start()
                }

                override fun onError(error: SdkError) {
                    currentState = PairingState.IDLE
                    callback.onError(error)
                }
            }
        )
    }

    fun isPaired(uuid: String? = null): Boolean {
        if (uuid != null) {
            return prefs.contains(keyFor(uuid))
        }
        return getPairedDevices().isNotEmpty()
    }

    fun savePairing(
        uuid: String,
        deviceName: String,
        appName: String,
        baseKey: ByteArray? = null,
        pairedAt: Long = System.currentTimeMillis()
    ) {
        val keyStr = if (baseKey != null && baseKey.isNotEmpty()) {
            "b64:" + android.util.Base64.encodeToString(baseKey, android.util.Base64.NO_WRAP)
        } else ""
        savePairingInternal(uuid, deviceName, appName, keyStr, pairedAt)
        refreshPairedDevices()
    }

    private fun savePairingInternal(
        uuid: String,
        deviceName: String,
        appName: String,
        baseKeyStr: String,
        pairedAt: Long
    ) {
        val json = JSONObject().apply {
            put("uuid", uuid)
            put("name", deviceName)
            put("appName", appName)
            put("baseKey", baseKeyStr)
            put("pairedAt", pairedAt)
        }
        prefs.edit().putString(keyFor(uuid), json.toString()).apply()
    }

    /** Parse stored value as JSON first, falling back to legacy pipe-separated format. */
    private fun parseStoredValue(value: String): JSONObject? {
        return try {
            JSONObject(value)
        } catch (_: Exception) {
            // Legacy pipe-separated format: uuid|name|appName|baseKey|pairedAt
            val parts = value.split("|", limit = 5)
            if (parts.size < 3) return null
            JSONObject().apply {
                put("uuid", parts.getOrNull(0) ?: "")
                put("name", parts.getOrNull(1) ?: "")
                put("appName", parts.getOrNull(2) ?: "")
                put("baseKey", parts.getOrNull(3) ?: "")
                put("pairedAt", parts.getOrNull(4)?.toLongOrNull() ?: System.currentTimeMillis())
            }
        }
    }

    fun getDeviceName(uuid: String): String? {
        val value = prefs.getString(keyFor(uuid), null) ?: return null
        return parseStoredValue(value)?.optString("name", null)
    }

    fun getPairedAppName(uuid: String): String? {
        val value = prefs.getString(keyFor(uuid), null) ?: return null
        return parseStoredValue(value)?.optString("appName", null)
    }

    fun getBaseKey(uuid: String): ByteArray? {
        val value = prefs.getString(keyFor(uuid), null) ?: return null
        val json = parseStoredValue(value) ?: return null
        val keyStr = json.optString("baseKey", "") ?: return null
        if (keyStr.isEmpty()) return null
        if (keyStr.startsWith("b64:")) {
            return try {
                android.util.Base64.decode(keyStr.substring(4), android.util.Base64.NO_WRAP)
            } catch (e: Exception) {
                null
            }
        }
        // Legacy comma-separated byte format
        return try {
            keyStr.split(",").map {
                val v = it.toIntOrNull() ?: 0
                v.toByte()
            }.toByteArray()
        } catch (e: Exception) {
            null
        }
    }


    fun getPairedDevices(): List<PairedDevice> {
        return prefs.all.mapNotNull { (key, value) ->
            if (!key.startsWith("pairing_uuid_")) return@mapNotNull null
            val uuid = key.removePrefix("pairing_uuid_")
            val json = parseStoredValue(value as? String ?: return@mapNotNull null) ?: return@mapNotNull null
            val name = json.optString("name", "")
            val appName = json.optString("appName", "")
            val pairedAt = json.optLong("pairedAt", System.currentTimeMillis())
            PairedDevice(uuid, name, appName, pairedAt)
        }
    }

    fun unpair(uuid: String) {
        prefs.edit().remove(keyFor(uuid)).apply()
        refreshPairedDevices()
    }

    fun unpairAll() {
        val editor = prefs.edit()
        for (key in prefs.all.keys) {
            if (key.startsWith("pairing_")) {
                editor.remove(key)
            }
        }
        editor.apply()
        refreshPairedDevices()
    }

    private fun transitionTo(state: PairingState, callback: PairingCallback) {
        currentState = state
        when (state) {
            PairingState.CONNECTING -> callback.onConnecting()
            PairingState.REGISTERING -> callback.onRegistering()
            PairingState.PAIRED -> { /* PAIRED 是配对流程终态，回调 onPaired() 由 startPairing() 在 transitionTo 后统一触发 */ }
            PairingState.IDLE -> { /* reset */ }
        }
    }

    private fun keyFor(uuid: String): String = "pairing_uuid_$uuid"

    private fun deriveBaseKey(packageName: String, random: ByteArray): ByteArray {
        val ikm = packageName.toByteArray(Charsets.UTF_8) + random
        return com.ble.notification.crypto.NativeCrypto.hkdfSha256(
            com.ble.notification.crypto.NativeCrypto.SALT, ikm, 32
        ) ?: throw IllegalStateException("HKDF key derivation failed")
    }

    private fun getAndroidId(): String {
        return android.provider.Settings.Secure.getString(
            context.contentResolver,
            android.provider.Settings.Secure.ANDROID_ID
        ) ?: "unknown_android"
    }

    private fun getDeviceName(): String {
        return try {
            val name = android.provider.Settings.Global.getString(context.contentResolver, "device_name")
            if (name.isNullOrBlank()) android.os.Build.MODEL else name
        } catch (e: Exception) {
            android.os.Build.MODEL ?: "Android Device"
        }
    }

    private fun sendAppIcon(
        gatt: android.bluetooth.BluetoothGatt,
        characteristic: android.bluetooth.BluetoothGattCharacteristic,
        packageName: String
    ) {
        android.util.Log.d("Pairing", "sendAppIcon: start for package=$packageName")
        val iconBytes = extractAppIcon(packageName)
        if (iconBytes == null || iconBytes.isEmpty()) {
            android.util.Log.w("Pairing", "sendAppIcon: iconBytes is null or empty, aborting icon send")
            return
        }

        val chunkSize = ICON_TRANSFER_CHUNK_SIZE
        val totalSeq = (iconBytes.size + chunkSize - 1) / chunkSize
        android.util.Log.d("Pairing", "sendAppIcon: iconBytes size=${iconBytes.size}, totalSeq=$totalSeq")

        try { Thread.sleep(100) } catch (_: InterruptedException) {}

        // 使用标准的 WRITE_TYPE_DEFAULT 配合 sleep 间隔，避开 WinRT 对 WRITE_TYPE_NO_RESPONSE 的 COM Crash
        val writeType = android.bluetooth.BluetoothGattCharacteristic.WRITE_TYPE_DEFAULT

        for (seq in 0 until totalSeq) {
            val start = seq * chunkSize
            val end = minOf(start + chunkSize, iconBytes.size)
            val chunk = iconBytes.copyOfRange(start, end)
            val iconFrame = FrameEncoder.encodeIconData(chunk, seq, totalSeq)

            var sent = false
            for (retry in 0 until 5) {
                val ok = com.ble.notification.ble.BleCompat.writeCharacteristic(gatt, characteristic, iconFrame, writeType)
                if (ok) {
                    sent = true
                    break
                }
                try { Thread.sleep(30) } catch (_: InterruptedException) {}
            }
            android.util.Log.d("Pairing", "Sent ICON_DATA frame $seq/$totalSeq, success=$sent")
            try { Thread.sleep(50) } catch (_: InterruptedException) {}
        }

        val iconEndFrame = FrameEncoder.encodeIconEnd(iconBytes.size)
        var endSent = false
        for (retry in 0 until 5) {
            val ok = com.ble.notification.ble.BleCompat.writeCharacteristic(gatt, characteristic, iconEndFrame, writeType)
            if (ok) { endSent = true; break }
            try { Thread.sleep(30) } catch (_: InterruptedException) {}
        }
        android.util.Log.d("Pairing", "App icon ICON_END sent, success=$endSent")
    }

    private fun extractAppIcon(packageName: String): ByteArray? {
        return try {
            val pm = context.packageManager
            val appInfo = pm.getApplicationInfo(packageName, 0)
            val iconRes = appInfo.icon
            val drawable: Drawable = if (iconRes != 0) {
                val resources = pm.getResourcesForApplication(appInfo)
                val loaded = try {
                    // 按最高密度（xxxhdpi）加载包内图标；AdaptiveIconDrawable 由系统矢量图层按目标尺寸渲染
                    resources.getDrawableForDensity(iconRes, DisplayMetrics.DENSITY_XXXHIGH, context.theme)
                } catch (e: Throwable) {
                    null
                }
                loaded ?: pm.getApplicationIcon(appInfo)
            } else {
                pm.getApplicationIcon(appInfo)
            }

            // 协议总帧数受 seq/total_seq（u8）限制，最多 255 片
            for (size in intArrayOf(256, 192, 128)) {
                val bytes = renderIconToPng(drawable, size)
                if (bytes.size <= MAX_ICON_BYTES) {
                    if (size != 256) {
                        android.util.Log.w(
                            "Pairing",
                            "extractAppIcon: 256px PNG too large, fallback to ${size}px (bytes=${bytes.size})"
                        )
                    }
                    android.util.Log.d("Pairing", "extractAppIcon: SUCCESS, size=${size}x${size}, bytes=${bytes.size}")
                    return bytes
                }
                android.util.Log.w(
                    "Pairing",
                    "extractAppIcon: ${size}px PNG exceeds protocol limit (bytes=${bytes.size}, max=$MAX_ICON_BYTES)"
                )
            }
            android.util.Log.e("Pairing", "extractAppIcon: FAILED, icon exceeds protocol size limit")
            null
        } catch (e: Throwable) {
            android.util.Log.e("Pairing", "extractAppIcon: FAILED for package=$packageName", e)
            null
        }
    }

    private fun renderIconToPng(drawable: Drawable, size: Int): ByteArray {
        val bitmap = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        try {
            val canvas = Canvas(bitmap)
            val bounds = if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O &&
                drawable is android.graphics.drawable.AdaptiveIconDrawable
            ) {
                // Adaptive Icon 画布为 108dp，桌面仅显示中央 72dp 可见区域；放大 1.5 倍后居中裁切
                val inset = size / 4
                Rect(-inset, -inset, size + inset, size + inset)
            } else {
                Rect(0, 0, size, size)
            }
            drawable.setBounds(bounds)
            drawable.draw(canvas)
            val stream = ByteArrayOutputStream()
            bitmap.compress(Bitmap.CompressFormat.PNG, 100, stream)
            return stream.toByteArray()
        } finally {
            bitmap.recycle()
        }
    }
}


