package com.playout.app;

import android.Manifest;
import android.app.Activity;
import android.app.ActivityManager;
import android.app.UiModeManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.content.res.Configuration;
import android.media.AudioManager;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.provider.DocumentsContract;
import android.provider.Settings;
import android.util.Base64;
import android.util.Log;
import android.view.inputmethod.InputMethodManager;
import android.webkit.JavascriptInterface;
import android.webkit.WebView;

import androidx.core.content.FileProvider;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayDeque;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * window.PlayOutAndroid: the one object the page talks to (src/renderer/src/api/android/bridge.ts lists every method
 * with its arguments and result). The page calls invoke(callId, method, argsJson); the method runs on a background
 * thread and the answer goes back with window.__playoutAndroid.resolve(callId, ok, json), where json is the result
 * as JSON text ("" for nothing) or, when ok is false, a message the page can show as it is.
 */
public final class Bridge {
    private static final String FILES_AUTHORITY = "com.playout.app.files";
    private static final int REQUEST_FOLDER = 4101;
    private static final int REQUEST_FILE = 4102;
    private static final int REQUEST_ALL_FILES = 4103;
    private static final int REQUEST_STORAGE_PERMISSION = 4104;
    private static final int MAX_HTTP_BYTES = 32 * 1024 * 1024;
    /** A method that answers later (after a system screen closes) returns this instead of a result. */
    private static final String DEFERRED = "__playout_deferred__";

    private final Activity activity;
    private final WebView web;
    private final File mediaDir;
    private final File storeDir;
    private final ExecutorService executor = Executors.newFixedThreadPool(4);
    private final Object pendingLock = new Object();
    private String pendingFolder;
    private String pendingFile;
    private String pendingAllFiles;

    Bridge(Activity activity, WebView web, File mediaDir) {
        this.activity = activity;
        this.web = web;
        this.mediaDir = mediaDir;
        this.storeDir = new File(activity.getFilesDir(), "store");
        //noinspection ResultOfMethodCallIgnored
        storeDir.mkdirs();
    }

    void shutdown() {
        executor.shutdownNow();
    }

    // ------------------------------------------------------------------------------------------------------------
    // Page <-> shell
    // ------------------------------------------------------------------------------------------------------------

    @JavascriptInterface
    public void invoke(final String callId, final String method, final String argsJson) {
        executor.execute(() -> {
            try {
                JSONObject args = argsJson == null || argsJson.isEmpty() ? new JSONObject() : new JSONObject(argsJson);
                String result = call(method, args, callId);
                if (!DEFERRED.equals(result)) resolve(callId, true, result == null ? "" : result);
            } catch (Throwable t) {
                Log.w(MainActivity.TAG, method + " failed", t);
                String message = t.getMessage();
                resolve(callId, false, message == null || message.isEmpty() ? t.getClass().getSimpleName() : message);
            }
        });
    }

    private void resolve(String callId, boolean ok, String json) {
        final String script = "window.__playoutAndroid&&window.__playoutAndroid.resolve("
                + JSONObject.quote(callId) + "," + ok + "," + JSONObject.quote(json) + ")";
        web.post(() -> web.evaluateJavascript(script, null));
    }

    /** Push an event to the page. `json` is the payload as JSON text. */
    void emit(String name, String json) {
        final String script = "window.__playoutAndroid&&window.__playoutAndroid.event("
                + JSONObject.quote(name) + "," + JSONObject.quote(json) + ")";
        web.post(() -> web.evaluateJavascript(script, null));
    }

    private String call(String method, JSONObject args, String callId) throws Exception {
        switch (method) {
            case "getAppInfo":
                return appInfo();
            case "listApps":
                return listApps();
            case "launchApp":
                launchApp(args.getString("packageName"));
                return null;
            case "launchIntent":
                launchIntent(args);
                return null;
            case "uninstallApp":
                start(new Intent(Intent.ACTION_DELETE, Uri.parse("package:" + args.getString("packageName"))));
                return null;
            case "openAppDetails":
                start(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:" + args.getString("packageName"))));
                return null;
            case "walk":
                return walk(args.getString("path"), args.optInt("maxDepth", 10), args.optInt("maxEntries", 100000));
            case "listDir":
                return listDir(args.getString("path"));
            case "stat": {
                File file = new File(args.getString("path"));
                return file.exists() ? entry(file).toString() : "null";
            }
            case "readExternalText":
                return quoteOrNull(readExternalText(args.getString("path"), args.optInt("maxBytes", 65536)));
            case "readTextFile":
                return quoteOrNull(readStore(args.getString("name")));
            case "writeTextFile":
                writeStore(args.getString("name"), args.getString("text"));
                return null;
            case "httpFetch":
                return httpFetch(args);
            case "downloadToMedia":
                return quoteOrNull(downloadToMedia(args.getString("url"), args.getString("name")));
            case "importMedia":
                return JSONObject.quote(importMedia(args.getString("path"), args.getString("name")));
            case "deleteMedia": {
                File file = mediaFile(args.getString("name"));
                //noinspection ResultOfMethodCallIgnored
                file.delete();
                return null;
            }
            case "getSystemStatus":
                return SystemWatcher.statusJson(activity);
            case "setVolume":
                setVolume(args.getInt("level"));
                return null;
            case "setMuted":
                setMuted(args.getBoolean("muted"));
                return null;
            case "setBrightness": {
                final int percent = args.getInt("percent");
                activity.runOnUiThread(() -> SystemWatcher.setBrightness(activity, percent));
                return null;
            }
            case "openSettings":
                openSettings(args.optString("page", ""));
                return null;
            case "pickFolder":
                return pickFolder(callId);
            case "pickFile":
                return pickFile(callId, args.optJSONArray("mimeTypes"));
            case "hasAllFilesAccess":
                return String.valueOf(hasAllFilesAccess());
            case "requestAllFilesAccess":
                return requestAllFilesAccess(callId);
            case "openUrl":
                start(new Intent(Intent.ACTION_VIEW, Uri.parse(args.getString("url"))));
                return null;
            case "showKeyboard":
                activity.runOnUiThread(() -> {
                    InputMethodManager imm =
                            (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
                    if (imm != null) imm.showSoftInput(web, 0);
                });
                return null;
            case "moveToBack":
                activity.runOnUiThread(() -> activity.moveTaskToBack(true));
                return null;
            case "getMemory":
                return memory();
            default:
                throw new IllegalArgumentException("Unknown method " + method);
        }
    }

    private static String quoteOrNull(String text) {
        return text == null ? "null" : JSONObject.quote(text);
    }

    private void start(Intent intent) {
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        activity.startActivity(intent);
    }

    // ------------------------------------------------------------------------------------------------------------
    // Apps
    // ------------------------------------------------------------------------------------------------------------

    private String appInfo() throws Exception {
        PackageInfo info = activity.getPackageManager().getPackageInfo(activity.getPackageName(), 0);
        File external = Environment.getExternalStorageDirectory();
        UiModeManager ui = (UiModeManager) activity.getSystemService(Context.UI_MODE_SERVICE);
        JSONObject o = new JSONObject();
        o.put("version", info.versionName == null ? "" : info.versionName);
        o.put("filesDir", activity.getFilesDir().getAbsolutePath());
        o.put("externalRoot", external.getAbsolutePath());
        o.put("defaultRomsRoot", new File(external, "ROMs").getAbsolutePath());
        o.put("sdk", Build.VERSION.SDK_INT);
        o.put("model", Build.MANUFACTURER + " " + Build.MODEL);
        o.put("television", ui != null && ui.getCurrentModeType() == Configuration.UI_MODE_TYPE_TELEVISION);
        return o.toString();
    }

    /** Every app with a launcher entry (phone or TV launcher), once per package. */
    private String listApps() throws JSONException {
        PackageManager pm = activity.getPackageManager();
        Map<String, ApplicationInfo> found = new LinkedHashMap<>();
        for (String category : new String[]{Intent.CATEGORY_LAUNCHER, Intent.CATEGORY_LEANBACK_LAUNCHER}) {
            Intent main = new Intent(Intent.ACTION_MAIN);
            main.addCategory(category);
            List<ResolveInfo> activities = pm.queryIntentActivities(main, 0);
            for (ResolveInfo resolved : activities) {
                if (resolved.activityInfo == null || resolved.activityInfo.applicationInfo == null) continue;
                ApplicationInfo app = resolved.activityInfo.applicationInfo;
                if (!found.containsKey(app.packageName)) found.put(app.packageName, app);
            }
        }
        JSONArray list = new JSONArray();
        for (ApplicationInfo app : found.values()) {
            JSONObject o = new JSONObject();
            o.put("packageName", app.packageName);
            CharSequence label = pm.getApplicationLabel(app);
            o.put("label", label == null ? app.packageName : label.toString());
            boolean game = app.category == ApplicationInfo.CATEGORY_GAME
                    || (app.flags & ApplicationInfo.FLAG_IS_GAME) != 0;
            o.put("isGame", game);
            o.put("isSystem", (app.flags & ApplicationInfo.FLAG_SYSTEM) != 0);
            long size = 0;
            if (app.sourceDir != null) size += new File(app.sourceDir).length();
            if (app.splitSourceDirs != null) {
                for (String split : app.splitSourceDirs) size += new File(split).length();
            }
            o.put("apkSize", size);
            long first = 0;
            long updated = 0;
            try {
                PackageInfo info = pm.getPackageInfo(app.packageName, 0);
                first = info.firstInstallTime;
                updated = info.lastUpdateTime;
                if (info.versionName != null) o.put("versionName", info.versionName);
            } catch (PackageManager.NameNotFoundException ignored) {
                // Removed while listing.
            }
            o.put("firstInstallTime", first);
            o.put("lastUpdateTime", updated);
            list.put(o);
        }
        return list.toString();
    }

    private void launchApp(String packageName) {
        PackageManager pm = activity.getPackageManager();
        Intent intent = pm.getLaunchIntentForPackage(packageName);
        if (intent == null) intent = pm.getLeanbackLaunchIntentForPackage(packageName);
        if (intent == null) throw new IllegalStateException("This app is not installed any more, or cannot be opened.");
        start(intent);
    }

    /** Start an emulator's activity with a ROM (AndroidIntentSpec). */
    private void launchIntent(JSONObject spec) throws JSONException {
        String packageName = spec.getString("packageName");
        String activityName = spec.optString("activity", "");
        Intent intent;
        if (activityName.isEmpty()) {
            intent = activity.getPackageManager().getLaunchIntentForPackage(packageName);
            if (intent == null) throw new IllegalStateException(packageName + " is not installed.");
        } else {
            intent = new Intent();
            intent.setComponent(new ComponentName(packageName, activityName));
        }
        if (spec.has("action") && !spec.isNull("action")) intent.setAction(spec.getString("action"));
        if (spec.has("category") && !spec.isNull("category")) intent.addCategory(spec.getString("category"));

        Uri data = null;
        if (spec.has("dataFile") && !spec.isNull("dataFile")) {
            // The emulator is handed the file through PlayOut's provider, with the right to read it.
            data = FileProvider.getUriForFile(activity, FILES_AUTHORITY, new File(spec.getString("dataFile")));
            intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        } else if (spec.has("data") && !spec.isNull("data")) {
            data = Uri.parse(spec.getString("data"));
        }
        String mime = spec.has("mimeType") && !spec.isNull("mimeType") ? spec.getString("mimeType") : null;
        if (data != null && mime != null) intent.setDataAndType(data, mime);
        else if (data != null) intent.setData(data);
        else if (mime != null) intent.setType(mime);

        JSONArray extras = spec.optJSONArray("extras");
        for (int i = 0; extras != null && i < extras.length(); i++) {
            JSONObject extra = extras.getJSONObject(i);
            String key = extra.getString("key");
            String type = extra.optString("type", "string");
            if ("int".equals(type)) {
                intent.putExtra(key, extra.getInt("value"));
            } else if ("bool".equals(type)) {
                intent.putExtra(key, extra.getBoolean("value"));
            } else if ("stringArray".equals(type)) {
                JSONArray values = extra.getJSONArray("value");
                String[] array = new String[values.length()];
                for (int j = 0; j < array.length; j++) array[j] = values.getString(j);
                intent.putExtra(key, array);
            } else {
                intent.putExtra(key, extra.getString("value"));
            }
        }

        int flags = Intent.FLAG_ACTIVITY_NEW_TASK;
        JSONArray wanted = spec.optJSONArray("flags");
        for (int i = 0; wanted != null && i < wanted.length(); i++) {
            String flag = wanted.getString(i);
            if ("clearTask".equals(flag)) flags |= Intent.FLAG_ACTIVITY_CLEAR_TASK;
            else if ("clearTop".equals(flag)) flags |= Intent.FLAG_ACTIVITY_CLEAR_TOP;
            else if ("noHistory".equals(flag)) flags |= Intent.FLAG_ACTIVITY_NO_HISTORY;
        }
        intent.addFlags(flags);
        try {
            activity.startActivity(intent);
        } catch (SecurityException e) {
            throw new IllegalStateException("Android did not allow starting " + packageName
                    + " this way. Update the emulator, or choose another one for this system.");
        } catch (android.content.ActivityNotFoundException e) {
            throw new IllegalStateException(packageName + " has no screen that opens games this way. "
                    + "Update the emulator, or choose another one for this system.");
        }
    }

    // ------------------------------------------------------------------------------------------------------------
    // Files
    // ------------------------------------------------------------------------------------------------------------

    private static JSONObject entry(File file) throws JSONException {
        boolean dir = file.isDirectory();
        JSONObject o = new JSONObject();
        o.put("path", file.getAbsolutePath());
        o.put("name", file.getName());
        o.put("dir", dir);
        o.put("size", dir ? 0 : file.length());
        o.put("modified", file.lastModified());
        return o;
    }

    private String listDir(String path) throws JSONException {
        JSONArray list = new JSONArray();
        File[] children = new File(path).listFiles();
        if (children != null) {
            for (File child : children) list.put(entry(child));
        }
        return list.toString();
    }

    /** Everything below `path`, breadth first, down to maxDepth levels and at most maxEntries entries. */
    private String walk(String path, int maxDepth, int maxEntries) throws JSONException {
        JSONArray list = new JSONArray();
        boolean truncated = false;
        ArrayDeque<File> dirs = new ArrayDeque<>();
        ArrayDeque<Integer> depths = new ArrayDeque<>();
        dirs.add(new File(path));
        depths.add(0);
        outer:
        while (!dirs.isEmpty()) {
            File dir = dirs.poll();
            int depth = depths.poll();
            File[] children = dir.listFiles();
            if (children == null) continue;
            for (File child : children) {
                if (list.length() >= maxEntries) {
                    truncated = true;
                    break outer;
                }
                boolean isDir = child.isDirectory();
                list.put(entry(child));
                // Hidden folders (.thumbnails, .trash) hold no games and can be huge.
                if (isDir && depth < maxDepth && !child.getName().startsWith(".")) {
                    dirs.add(child);
                    depths.add(depth + 1);
                }
            }
        }
        JSONObject result = new JSONObject();
        result.put("entries", list);
        result.put("truncated", truncated);
        return result.toString();
    }

    private static byte[] readAll(InputStream in, int maxBytes) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buffer = new byte[16384];
        int total = 0;
        int read;
        while ((read = in.read(buffer)) != -1) {
            if (total + read > maxBytes) {
                out.write(buffer, 0, maxBytes - total);
                break;
            }
            out.write(buffer, 0, read);
            total += read;
        }
        return out.toByteArray();
    }

    private static String readExternalText(String path, int maxBytes) {
        File file = new File(path);
        if (!file.isFile()) return null;
        try (InputStream in = new FileInputStream(file)) {
            return new String(readAll(in, Math.max(1, maxBytes)), StandardCharsets.UTF_8);
        } catch (IOException e) {
            return null;
        }
    }

    private static String safeName(String name) {
        if (name == null || !name.matches("[A-Za-z0-9._-]{1,120}") || name.startsWith(".")) {
            throw new IllegalArgumentException("Bad file name");
        }
        return name;
    }

    private String readStore(String name) throws IOException {
        File file = new File(storeDir, safeName(name));
        if (!file.isFile()) return null;
        try (InputStream in = new FileInputStream(file)) {
            return new String(readAll(in, Integer.MAX_VALUE - 16384), StandardCharsets.UTF_8);
        }
    }

    /** Written beside the file and renamed over it: a crash never leaves half a library. */
    private synchronized void writeStore(String name, String text) throws IOException {
        File file = new File(storeDir, safeName(name));
        File tmp = new File(storeDir, file.getName() + ".tmp");
        try (OutputStream out = new FileOutputStream(tmp)) {
            out.write(text.getBytes(StandardCharsets.UTF_8));
        }
        if (!tmp.renameTo(file)) throw new IOException("Cannot save " + name);
    }

    private File mediaFile(String name) {
        return new File(mediaDir, safeName(name));
    }

    private static String mediaUrl(String name) {
        return MainActivity.ORIGIN + "media/" + name;
    }

    // ------------------------------------------------------------------------------------------------------------
    // Network
    // ------------------------------------------------------------------------------------------------------------

    private static HttpURLConnection open(String url, int timeoutMs) throws IOException {
        if (!url.startsWith("https://") && !url.startsWith("http://")) {
            throw new IOException("Only http and https addresses can be fetched");
        }
        HttpURLConnection connection = (HttpURLConnection) new URL(url).openConnection();
        connection.setConnectTimeout(timeoutMs);
        connection.setReadTimeout(timeoutMs);
        connection.setInstanceFollowRedirects(true);
        connection.setRequestProperty("User-Agent", "PlayOut-Android");
        return connection;
    }

    private String httpFetch(JSONObject args) throws Exception {
        HttpURLConnection connection = open(args.getString("url"), args.optInt("timeoutMs", 20000));
        try {
            String method = args.optString("method", "GET");
            connection.setRequestMethod(method);
            JSONObject headers = args.optJSONObject("headers");
            if (headers != null) {
                for (Iterator<String> it = headers.keys(); it.hasNext(); ) {
                    String key = it.next();
                    connection.setRequestProperty(key, headers.getString(key));
                }
            }
            if (args.has("body") && !args.isNull("body")) {
                connection.setDoOutput(true);
                try (OutputStream out = connection.getOutputStream()) {
                    out.write(args.getString("body").getBytes(StandardCharsets.UTF_8));
                }
            }
            int status = connection.getResponseCode();
            InputStream stream = status >= 400 ? connection.getErrorStream() : connection.getInputStream();
            byte[] body = stream == null ? new byte[0] : readAll(stream, MAX_HTTP_BYTES);
            if (stream != null) stream.close();
            JSONObject responseHeaders = new JSONObject();
            for (Map.Entry<String, List<String>> header : connection.getHeaderFields().entrySet()) {
                if (header.getKey() == null || header.getValue() == null || header.getValue().isEmpty()) continue;
                responseHeaders.put(header.getKey().toLowerCase(java.util.Locale.ROOT), header.getValue().get(0));
            }
            JSONObject result = new JSONObject();
            result.put("status", status);
            result.put("headers", responseHeaders);
            if (args.optBoolean("binary", false)) result.put("base64", Base64.encodeToString(body, Base64.NO_WRAP));
            else result.put("text", new String(body, StandardCharsets.UTF_8));
            return result.toString();
        } finally {
            connection.disconnect();
        }
    }

    /** Null when the server has no such file (404); the cached copy when it was fetched before. */
    private String downloadToMedia(String url, String name) throws IOException {
        File file = mediaFile(name);
        if (file.isFile() && file.length() > 0) return mediaUrl(name);
        HttpURLConnection connection = open(url, 20000);
        try {
            int status = connection.getResponseCode();
            if (status == 404 || status == 410) return null;
            if (status != 200) throw new IOException("The server answered " + status);
            File tmp = new File(mediaDir, name + ".part");
            try (InputStream in = connection.getInputStream(); OutputStream out = new FileOutputStream(tmp)) {
                copy(in, out);
            }
            if (tmp.length() == 0 || !tmp.renameTo(file)) {
                //noinspection ResultOfMethodCallIgnored
                tmp.delete();
                throw new IOException("The picture could not be saved");
            }
            return mediaUrl(name);
        } finally {
            connection.disconnect();
        }
    }

    private static void copy(InputStream in, OutputStream out) throws IOException {
        byte[] buffer = new byte[65536];
        int read;
        while ((read = in.read(buffer)) != -1) out.write(buffer, 0, read);
    }

    /** Copy a picture the user chose (a path, or the content:// address the file picker gave) into the media folder. */
    private String importMedia(String path, String name) throws IOException {
        File file = mediaFile(name);
        File tmp = new File(mediaDir, name + ".part");
        InputStream source = path.startsWith("content://")
                ? activity.getContentResolver().openInputStream(Uri.parse(path))
                : new FileInputStream(new File(path));
        if (source == null) throw new IOException("The picture cannot be read");
        try (InputStream in = source; OutputStream out = new FileOutputStream(tmp)) {
            copy(in, out);
        }
        if (file.exists() && !file.delete()) throw new IOException("The old picture cannot be replaced");
        if (!tmp.renameTo(file)) throw new IOException("The picture could not be saved");
        return mediaUrl(name);
    }

    // ------------------------------------------------------------------------------------------------------------
    // System
    // ------------------------------------------------------------------------------------------------------------

    private void setVolume(int level) {
        AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
        if (audio == null) return;
        int max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC);
        int value = Math.max(0, Math.min(max, Math.round(level * max / 100f)));
        try {
            if (value > 0) audio.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_UNMUTE, 0);
            audio.setStreamVolume(AudioManager.STREAM_MUSIC, value, 0);
        } catch (SecurityException e) {
            throw new IllegalStateException("Android does not allow changing the volume while Do Not Disturb is on.");
        }
    }

    private void setMuted(boolean muted) {
        AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
        if (audio == null) return;
        try {
            audio.adjustStreamVolume(AudioManager.STREAM_MUSIC,
                    muted ? AudioManager.ADJUST_MUTE : AudioManager.ADJUST_UNMUTE, 0);
        } catch (SecurityException e) {
            throw new IllegalStateException("Android does not allow changing the volume while Do Not Disturb is on.");
        }
    }

    private void openSettings(String page) {
        String action;
        Uri data = null;
        switch (page) {
            case "wifi":
                action = Settings.ACTION_WIFI_SETTINGS;
                break;
            case "bluetooth":
            case "gamepad":
                action = Settings.ACTION_BLUETOOTH_SETTINGS;
                break;
            case "display":
                action = Settings.ACTION_DISPLAY_SETTINGS;
                break;
            case "sound":
                action = Settings.ACTION_SOUND_SETTINGS;
                break;
            case "power":
                action = Settings.ACTION_BATTERY_SAVER_SETTINGS;
                break;
            case "apps":
                action = Settings.ACTION_MANAGE_APPLICATIONS_SETTINGS;
                break;
            case "storage":
                action = Settings.ACTION_INTERNAL_STORAGE_SETTINGS;
                break;
            case "home":
                action = Settings.ACTION_HOME_SETTINGS;
                break;
            case "all-files":
                if (Build.VERSION.SDK_INT >= 30) {
                    action = Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION;
                } else {
                    action = Settings.ACTION_APPLICATION_DETAILS_SETTINGS;
                }
                data = Uri.parse("package:" + activity.getPackageName());
                break;
            default:
                action = Settings.ACTION_SETTINGS;
        }
        try {
            Intent intent = new Intent(action);
            if (data != null) intent.setData(data);
            start(intent);
        } catch (Exception e) {
            // This device has no such page: the settings' front page.
            start(new Intent(Settings.ACTION_SETTINGS));
        }
    }

    private String memory() throws JSONException {
        ActivityManager manager = (ActivityManager) activity.getSystemService(Context.ACTIVITY_SERVICE);
        ActivityManager.MemoryInfo info = new ActivityManager.MemoryInfo();
        manager.getMemoryInfo(info);
        JSONObject o = new JSONObject();
        o.put("totalMb", info.totalMem / (1024 * 1024));
        o.put("usedMb", (info.totalMem - info.availMem) / (1024 * 1024));
        return o.toString();
    }

    // ------------------------------------------------------------------------------------------------------------
    // Pickers and the storage permission (answered when the system screen closes)
    // ------------------------------------------------------------------------------------------------------------

    private String pickFolder(String callId) {
        synchronized (pendingLock) {
            if (pendingFolder != null) resolve(pendingFolder, true, "null");
            pendingFolder = callId;
        }
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        activity.runOnUiThread(() -> {
            try {
                activity.startActivityForResult(intent, REQUEST_FOLDER);
            } catch (Exception e) {
                finishPending(REQUEST_FOLDER, false, "This device has no folder picker.");
            }
        });
        return DEFERRED;
    }

    private String pickFile(String callId, JSONArray mimeTypes) throws JSONException {
        synchronized (pendingLock) {
            if (pendingFile != null) resolve(pendingFile, true, "null");
            pendingFile = callId;
        }
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        if (mimeTypes != null && mimeTypes.length() == 1) {
            intent.setType(mimeTypes.getString(0));
        } else {
            intent.setType("*/*");
            if (mimeTypes != null && mimeTypes.length() > 1) {
                String[] types = new String[mimeTypes.length()];
                for (int i = 0; i < types.length; i++) types[i] = mimeTypes.getString(i);
                intent.putExtra(Intent.EXTRA_MIME_TYPES, types);
            }
        }
        activity.runOnUiThread(() -> {
            try {
                activity.startActivityForResult(intent, REQUEST_FILE);
            } catch (Exception e) {
                finishPending(REQUEST_FILE, false, "This device has no file picker.");
            }
        });
        return DEFERRED;
    }

    private boolean hasAllFilesAccess() {
        if (Build.VERSION.SDK_INT >= 30) return Environment.isExternalStorageManager();
        return activity.checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE)
                == PackageManager.PERMISSION_GRANTED;
    }

    private String requestAllFilesAccess(String callId) {
        if (hasAllFilesAccess()) return "true";
        synchronized (pendingLock) {
            if (pendingAllFiles != null) resolve(pendingAllFiles, true, "false");
            pendingAllFiles = callId;
        }
        activity.runOnUiThread(() -> {
            if (Build.VERSION.SDK_INT >= 30) {
                try {
                    activity.startActivityForResult(
                            new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                                    Uri.parse("package:" + activity.getPackageName())),
                            REQUEST_ALL_FILES);
                } catch (Exception first) {
                    try {
                        activity.startActivityForResult(
                                new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION), REQUEST_ALL_FILES);
                    } catch (Exception second) {
                        finishPending(REQUEST_ALL_FILES, true, "false");
                    }
                }
            } else {
                activity.requestPermissions(
                        new String[]{Manifest.permission.READ_EXTERNAL_STORAGE}, REQUEST_STORAGE_PERMISSION);
            }
        });
        return DEFERRED;
    }

    private void finishPending(int requestCode, boolean ok, String json) {
        String callId;
        synchronized (pendingLock) {
            if (requestCode == REQUEST_FOLDER) {
                callId = pendingFolder;
                pendingFolder = null;
            } else if (requestCode == REQUEST_FILE) {
                callId = pendingFile;
                pendingFile = null;
            } else {
                callId = pendingAllFiles;
                pendingAllFiles = null;
            }
        }
        if (callId != null) resolve(callId, ok, json);
    }

    void onPermissionResult(int requestCode, boolean granted) {
        if (requestCode == REQUEST_STORAGE_PERMISSION) finishPending(REQUEST_ALL_FILES, true, String.valueOf(granted));
    }

    void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == REQUEST_ALL_FILES) {
            finishPending(REQUEST_ALL_FILES, true, String.valueOf(hasAllFilesAccess()));
            return;
        }
        if (requestCode != REQUEST_FOLDER && requestCode != REQUEST_FILE) return;
        Uri uri = resultCode == Activity.RESULT_OK && data != null ? data.getData() : null;
        if (uri == null) {
            finishPending(requestCode, true, "null");
            return;
        }
        try {
            if (requestCode == REQUEST_FOLDER) {
                String path = pathOfDocument(DocumentsContract.getTreeDocumentId(uri), uri);
                if (path == null) {
                    finishPending(requestCode, false,
                            "Choose a folder on the device's own storage or its memory card.");
                } else {
                    finishPending(requestCode, true, JSONObject.quote(path));
                }
            } else {
                String path = null;
                try {
                    path = pathOfDocument(DocumentsContract.getDocumentId(uri), uri);
                } catch (Exception ignored) {
                    // Not a document of the storage provider: its content:// address is used as it is.
                }
                finishPending(requestCode, true, JSONObject.quote(path != null ? path : uri.toString()));
            }
        } catch (Exception e) {
            finishPending(requestCode, false, "That choice could not be read.");
        }
    }

    /** "primary:ROMs/snes" -> /storage/emulated/0/ROMs/snes; "1A2B-3C4D:roms" -> /storage/1A2B-3C4D/roms. */
    private static String pathOfDocument(String documentId, Uri uri) {
        if (!"com.android.externalstorage.documents".equals(uri.getAuthority()) || documentId == null) return null;
        int colon = documentId.indexOf(':');
        if (colon < 0) return null;
        String volume = documentId.substring(0, colon);
        String relative = documentId.substring(colon + 1);
        File base = "primary".equalsIgnoreCase(volume)
                ? Environment.getExternalStorageDirectory()
                : new File("/storage/" + volume);
        return relative.isEmpty() ? base.getAbsolutePath() : new File(base, relative).getAbsolutePath();
    }
}
