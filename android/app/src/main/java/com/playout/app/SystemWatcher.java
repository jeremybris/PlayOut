package com.playout.app;

import android.app.Activity;
import android.bluetooth.BluetoothAdapter;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.media.AudioManager;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.wifi.WifiInfo;
import android.net.wifi.WifiManager;
import android.os.BatteryManager;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.util.Log;
import android.view.WindowManager;

import androidx.core.content.ContextCompat;

import org.json.JSONException;
import org.json.JSONObject;

/**
 * The system bar's data (battery, network, Bluetooth, volume, brightness) and the broadcasts that change it, plus
 * app installs and removals. While PlayOut is in front, a change is pushed to the page as a "status" (or
 * "packages") event; nothing is watched in the background.
 */
final class SystemWatcher {
    private final Activity activity;
    private final Bridge bridge;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private boolean started;
    private String lastSent = "";

    private final BroadcastReceiver statusReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            schedulePush();
        }
    };

    private final BroadcastReceiver packageReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            String action = intent.getAction();
            String packageName = intent.getData() == null ? "" : intent.getData().getSchemeSpecificPart();
            String what = Intent.ACTION_PACKAGE_ADDED.equals(action) ? "added"
                    : Intent.ACTION_PACKAGE_REMOVED.equals(action) ? "removed" : "changed";
            try {
                JSONObject o = new JSONObject();
                o.put("packageName", packageName == null ? "" : packageName);
                o.put("action", what);
                bridge.emit("packages", o.toString());
            } catch (JSONException ignored) {
                // Strings only.
            }
        }
    };

    private final ConnectivityManager.NetworkCallback networkCallback = new ConnectivityManager.NetworkCallback() {
        @Override
        public void onAvailable(Network network) {
            schedulePush();
        }

        @Override
        public void onLost(Network network) {
            schedulePush();
        }

        @Override
        public void onCapabilitiesChanged(Network network, NetworkCapabilities capabilities) {
            schedulePush();
        }
    };

    private final Runnable push;

    SystemWatcher(Activity activity, Bridge bridge) {
        this.activity = activity;
        this.bridge = bridge;
        this.push = this::pushNow;
    }

    private void pushNow() {
        String json = statusJson(activity);
        // Signal strength wobbles all the time: only a status that differs is worth a redraw.
        if (json.equals(lastSent)) return;
        lastSent = json;
        bridge.emit("status", json);
    }

    void start() {
        if (started) return;
        started = true;
        IntentFilter status = new IntentFilter();
        status.addAction(Intent.ACTION_BATTERY_CHANGED);
        status.addAction("android.media.VOLUME_CHANGED_ACTION");
        status.addAction("android.media.STREAM_MUTE_CHANGED_ACTION");
        status.addAction(BluetoothAdapter.ACTION_STATE_CHANGED);
        ContextCompat.registerReceiver(activity, statusReceiver, status, ContextCompat.RECEIVER_EXPORTED);

        IntentFilter packages = new IntentFilter();
        packages.addAction(Intent.ACTION_PACKAGE_ADDED);
        packages.addAction(Intent.ACTION_PACKAGE_REMOVED);
        packages.addAction(Intent.ACTION_PACKAGE_REPLACED);
        packages.addDataScheme("package");
        ContextCompat.registerReceiver(activity, packageReceiver, packages, ContextCompat.RECEIVER_EXPORTED);

        try {
            ConnectivityManager cm = (ConnectivityManager) activity.getSystemService(Context.CONNECTIVITY_SERVICE);
            if (cm != null) cm.registerDefaultNetworkCallback(networkCallback);
        } catch (Exception e) {
            Log.w(MainActivity.TAG, "network changes are not watched", e);
        }
        lastSent = "";
        schedulePush();
    }

    void stop() {
        if (!started) return;
        started = false;
        handler.removeCallbacks(push);
        try {
            activity.unregisterReceiver(statusReceiver);
        } catch (Exception ignored) {
            // Not registered.
        }
        try {
            activity.unregisterReceiver(packageReceiver);
        } catch (Exception ignored) {
            // Not registered.
        }
        try {
            ConnectivityManager cm = (ConnectivityManager) activity.getSystemService(Context.CONNECTIVITY_SERVICE);
            if (cm != null) cm.unregisterNetworkCallback(networkCallback);
        } catch (Exception ignored) {
            // Not registered.
        }
    }

    private void schedulePush() {
        handler.removeCallbacks(push);
        handler.postDelayed(push, 250);
    }

    /** The status as the page's AndroidSystemStatus. Every part is read on its own: one failing never hides the rest. */
    static String statusJson(Activity activity) {
        JSONObject status = new JSONObject();
        try {
            status.put("battery", battery(activity));
            status.put("network", network(activity));
            status.put("bluetooth", bluetooth());
            status.put("volume", volume(activity));
            status.put("brightness", brightness(activity));
        } catch (JSONException e) {
            Log.w(MainActivity.TAG, "status", e);
        }
        return status.toString();
    }

    private static Object battery(Context context) throws JSONException {
        Intent intent = context.registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
        if (intent == null) return JSONObject.NULL;
        int level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1);
        int scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, 100);
        int state = intent.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN);
        boolean present = intent.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true) && level >= 0;
        // A TV box reports no battery: no battery icon then.
        if (!present) return JSONObject.NULL;
        JSONObject o = new JSONObject();
        o.put("present", true);
        o.put("percent", Math.max(0, Math.min(100, Math.round(level * 100f / Math.max(1, scale)))));
        o.put("charging", state == BatteryManager.BATTERY_STATUS_CHARGING
                || state == BatteryManager.BATTERY_STATUS_FULL);
        return o;
    }

    private static JSONObject network(Context context) throws JSONException {
        JSONObject o = new JSONObject();
        o.put("connected", false);
        o.put("kind", "none");
        try {
            ConnectivityManager cm = (ConnectivityManager) context.getSystemService(Context.CONNECTIVITY_SERVICE);
            Network active = cm == null ? null : cm.getActiveNetwork();
            NetworkCapabilities caps = active == null ? null : cm.getNetworkCapabilities(active);
            if (caps == null) return o;
            o.put("connected", true);
            if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
                o.put("kind", "wifi");
                int rssi = Integer.MIN_VALUE;
                if (Build.VERSION.SDK_INT >= 29) rssi = caps.getSignalStrength();
                if (rssi == Integer.MIN_VALUE) {
                    WifiManager wifi = (WifiManager) context.getApplicationContext()
                            .getSystemService(Context.WIFI_SERVICE);
                    WifiInfo info = wifi == null ? null : wifi.getConnectionInfo();
                    if (info != null) rssi = info.getRssi();
                }
                if (rssi != Integer.MIN_VALUE && rssi < 0) {
                    // -100 dBm is nothing, -50 dBm and better is full; in steps of ten so it does not flicker.
                    int percent = Math.max(0, Math.min(100, (rssi + 100) * 2));
                    o.put("signal", Math.round(percent / 10f) * 10);
                }
            } else {
                // Ethernet, and mobile data: shown as a wired connection (there is no third kind).
                o.put("kind", "ethernet");
            }
        } catch (Exception e) {
            Log.w(MainActivity.TAG, "network status", e);
        }
        return o;
    }

    private static JSONObject bluetooth() throws JSONException {
        JSONObject o = new JSONObject();
        boolean available = false;
        boolean on = false;
        try {
            BluetoothAdapter adapter = BluetoothAdapter.getDefaultAdapter();
            if (adapter != null) {
                on = adapter.getState() == BluetoothAdapter.STATE_ON;
                available = true;
            }
        } catch (Exception e) {
            // No permission to ask on this Android version: no Bluetooth icon.
            available = false;
        }
        o.put("available", available);
        o.put("on", on);
        return o;
    }

    private static Object volume(Context context) throws JSONException {
        AudioManager audio = (AudioManager) context.getSystemService(Context.AUDIO_SERVICE);
        if (audio == null) return JSONObject.NULL;
        int max = Math.max(1, audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC));
        int current = audio.getStreamVolume(AudioManager.STREAM_MUSIC);
        JSONObject o = new JSONObject();
        o.put("level", Math.round(current * 100f / max));
        o.put("muted", audio.isStreamMute(AudioManager.STREAM_MUSIC) || current == 0);
        return o;
    }

    private static Object brightness(Activity activity) {
        float own = activity.getWindow().getAttributes().screenBrightness;
        if (own >= 0f) return Math.round(own * 100f);
        try {
            int system = Settings.System.getInt(activity.getContentResolver(), Settings.System.SCREEN_BRIGHTNESS);
            return Math.max(1, Math.min(100, Math.round(system * 100f / 255f)));
        } catch (Exception e) {
            return JSONObject.NULL;
        }
    }

    static void setBrightness(Activity activity, int percent) {
        WindowManager.LayoutParams params = activity.getWindow().getAttributes();
        params.screenBrightness = Math.max(0.01f, Math.min(1f, percent / 100f));
        activity.getWindow().setAttributes(params);
    }
}
