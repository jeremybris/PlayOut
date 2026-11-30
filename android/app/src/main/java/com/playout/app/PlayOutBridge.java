package com.playout.app;

import android.app.Activity;
import android.app.ActivityManager;
import android.app.AlertDialog;
import android.bluetooth.BluetoothAdapter;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.RectF;
import android.graphics.Shader;
import android.graphics.drawable.Drawable;
import android.media.AudioManager;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.Uri;
import android.net.wifi.WifiInfo;
import android.net.wifi.WifiManager;
import android.os.BatteryManager;
import android.os.Build;
import android.os.Environment;
import android.os.StatFs;
import android.os.storage.StorageManager;
import android.os.storage.StorageVolume;
import android.provider.DocumentsContract;
import android.provider.Settings;
import android.util.Base64;
import android.util.Log;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.webkit.JavascriptInterface;
import android.webkit.MimeTypeMap;
import android.webkit.WebView;

import androidx.core.content.FileProvider;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.RandomAccessFile;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * The native half of android/web/backend/native.ts: one method name with JSON arguments in, a JSON answer out.
 * {@link #invokeSync} answers at once (the fs shim's *Sync calls); {@link #invoke} runs on a worker thread and
 * answers through window.__playoutNativeResult. A failure carries Node's error code (ENOENT, EACCES...), since the
 * JavaScript on the other side is PlayOut's own Node code.
 */
public class PlayOutBridge {
    private static final String TAG = MainActivity.TAG;
    private static final String EXTERNAL_DOCS = "com.android.externalstorage.documents";

    private final Activity activity;
    private final WebView webView;
    private final ExecutorService workers = Executors.newFixedThreadPool(6);
    /** The call waiting for a picker's result (one picker at a time). */
    private int pendingPicker = -1;

    static class BridgeException extends Exception {
        final String code;

        BridgeException(String code, String message) {
            super(message);
            this.code = code;
        }
    }

    PlayOutBridge(Activity activity, WebView webView) {
        this.activity = activity;
        this.webView = webView;
    }

    File userDataDir() {
        return new File(activity.getFilesDir(), "userdata");
    }

    void shutdown() {
        workers.shutdownNow();
    }

    // --- the two entry points ---------------------------------------------------------------------------------

    @JavascriptInterface
    public String invokeSync(String method, String argsJson) {
        return answer(method, argsJson).toString();
    }

    @JavascriptInterface
    public void invoke(final int id, final String method, final String argsJson) {
        if (method.startsWith("dialog.")) {
            activity.runOnUiThread(() -> openPicker(id, method, argsJson));
            return;
        }
        workers.execute(() -> deliver(id, answer(method, argsJson)));
    }

    private JSONObject answer(String method, String argsJson) {
        JSONObject out = new JSONObject();
        try {
            try {
                Object value = dispatch(method, new JSONArray(argsJson));
                out.put("ok", true);
                out.put("value", value == null ? JSONObject.NULL : value);
            } catch (BridgeException e) {
                out.put("ok", false).put("code", e.code).put("message", e.code + ": " + e.getMessage());
            } catch (FileNotFoundException e) {
                out.put("ok", false).put("code", "ENOENT").put("message", "ENOENT: " + e.getMessage());
            } catch (SecurityException e) {
                out.put("ok", false).put("code", "EACCES").put("message", "EACCES: " + e.getMessage());
            } catch (Exception e) {
                Log.w(TAG, method + " failed", e);
                out.put("ok", false).put("code", "EFAIL")
                        .put("message", e.getMessage() == null ? e.toString() : e.getMessage());
            }
        } catch (JSONException impossible) {
            Log.e(TAG, "answer", impossible);
        }
        return out;
    }

    private void deliver(final int id, final JSONObject answer) {
        final String script = "window.__playoutNativeResult&&window.__playoutNativeResult(" + id + ","
                + answer.toString() + ")";
        webView.post(() -> webView.evaluateJavascript(script, null));
    }

    private void deliverValue(int id, Object value) {
        try {
            deliver(id, new JSONObject().put("ok", true).put("value", value == null ? JSONObject.NULL : value));
        } catch (JSONException ignored) {
        }
    }

    private void deliverError(int id, String code, String message) {
        try {
            deliver(id, new JSONObject().put("ok", false).put("code", code).put("message", message));
        } catch (JSONException ignored) {
        }
    }

    /** An event of the shell's own (resume, pause, packages, status, back). */
    void emit(final String event, final JSONObject payload) {
        final String script = "window.__playoutNativeEvent&&window.__playoutNativeEvent("
                + JSONObject.quote(event) + "," + payload.toString() + ")";
        webView.post(() -> webView.evaluateJavascript(script, null));
    }

    // --- dispatch ---------------------------------------------------------------------------------------------

    private Object dispatch(String method, JSONArray a) throws Exception {
        switch (method) {
            // files
            case "fs.stat":
                return stat(a.getString(0));
            case "fs.readdir":
                return readdir(a.getString(0));
            case "fs.readFile":
                return readFile(a.getString(0), a.optString(1, "utf8"), a.isNull(2) ? -1 : a.getLong(2),
                        a.isNull(3) ? -1 : a.getLong(3));
            case "fs.writeFile":
                writeFile(a.getString(0), a.getString(1), a.optString(2, "utf8"), a.optBoolean(3, false));
                return null;
            case "fs.mkdir":
                mkdir(a.getString(0));
                return null;
            case "fs.rm":
                deleteRecursively(new File(a.getString(0)));
                return null;
            case "fs.rename":
                rename(a.getString(0), a.getString(1));
                return null;
            case "fs.copyFile":
                copyFile(new File(a.getString(0)), new File(a.getString(1)));
                return null;
            case "fs.utimes":
                //noinspection ResultOfMethodCallIgnored
                new File(a.getString(0)).setLastModified(a.getLong(1));
                return null;
            case "fs.documentUri":
                return documentUri(a.getString(0), a.optString(1, ""));
            case "fs.providerUri":
                return providerUri(a.getString(0)).toString();
            // network
            case "http.fetch":
                return httpFetch(a.getJSONObject(0));
            // apps and intents
            case "apps.list":
                return listApps();
            case "apps.art":
                return appArt(a.getString(0), a.getString(1));
            case "apps.launch":
                launchApp(a.getString(0));
                return null;
            case "apps.details":
                startOnUi(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:" + a.getString(0))));
                return null;
            case "apps.uninstall":
                startOnUi(new Intent(Intent.ACTION_DELETE, Uri.parse("package:" + a.getString(0))));
                return null;
            case "intent.resolve":
                return resolveComponent(a.getJSONArray(0));
            case "intent.start":
                startIntent(a.getJSONObject(0));
                return null;
            // system
            case "sys.info":
                return info();
            case "sys.status":
                return status();
            case "sys.setVolume":
                setVolume(a.getInt(0));
                return null;
            case "sys.setMuted":
                setMuted(a.getBoolean(0));
                return null;
            case "sys.setBrightness":
                setBrightness(a.getInt(0));
                return null;
            case "sys.openSettings":
                openSettings(a.getString(0));
                return null;
            case "sys.openUrl":
                startOnUi(new Intent(Intent.ACTION_VIEW, Uri.parse(a.getString(0))));
                return null;
            case "sys.openPath":
                openPath(a.getString(0));
                return null;
            case "sys.hasStorageAccess":
                return hasStorageAccess();
            case "sys.requestStorageAccess":
                requestStorageAccess();
                return hasStorageAccess();
            case "sys.setFullscreen":
                return null;
            case "sys.showKeyboard":
                activity.runOnUiThread(() -> {
                    InputMethodManager imm =
                            (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
                    if (imm != null) imm.showSoftInput(webView, InputMethodManager.SHOW_IMPLICIT);
                });
                return null;
            case "sys.exit":
                activity.runOnUiThread(activity::finishAndRemoveTask);
                return null;
            case "sys.minimize":
                activity.runOnUiThread(() -> activity.moveTaskToBack(true));
                return null;
            case "sys.volumes":
                return volumes();
            case "sys.clipboard":
                return clipboardText();
            case "sys.log":
                Log.i(TAG, a.optString(0));
                return null;
            default:
                throw new BridgeException("ENOSYS", "unknown native method " + method);
        }
    }

    // --- files --------------------------------------------------------------------------------------------------

    private static BridgeException noEntry(String path) {
        return new BridgeException("ENOENT", "no such file or directory, '" + path + "'");
    }

    private JSONObject stat(String path) throws Exception {
        File f = new File(path);
        if (!f.exists()) throw noEntry(path);
        return new JSONObject()
                .put("type", f.isDirectory() ? "dir" : "file")
                .put("size", f.isDirectory() ? 0 : f.length())
                .put("mtimeMs", f.lastModified());
    }

    private JSONArray readdir(String path) throws Exception {
        File dir = new File(path);
        if (!dir.exists()) throw noEntry(path);
        if (!dir.isDirectory()) throw new BridgeException("ENOTDIR", "not a directory, '" + path + "'");
        File[] files = dir.listFiles();
        if (files == null) throw new BridgeException("EACCES", "permission denied, '" + path + "'");
        JSONArray out = new JSONArray();
        for (File f : files)
            out.put(new JSONObject().put("name", f.getName()).put("type", f.isDirectory() ? "dir" : "file"));
        return out;
    }

    private String readFile(String path, String encoding, long offset, long length) throws Exception {
        File f = new File(path);
        if (!f.exists()) throw noEntry(path);
        if (f.isDirectory()) throw new BridgeException("EISDIR", "illegal operation on a directory, '" + path + "'");
        byte[] bytes;
        if (offset >= 0 || length >= 0) {
            long from = Math.max(0, offset);
            long size = Math.max(0, Math.min(length < 0 ? Long.MAX_VALUE : length, f.length() - from));
            bytes = new byte[(int) size];
            try (RandomAccessFile raf = new RandomAccessFile(f, "r")) {
                raf.seek(from);
                raf.readFully(bytes);
            }
        } else {
            try (InputStream in = new FileInputStream(f)) {
                bytes = readAll(in);
            }
        }
        if ("utf8".equals(encoding)) return new String(bytes, StandardCharsets.UTF_8);
        return Base64.encodeToString(bytes, Base64.NO_WRAP);
    }

    private void writeFile(String path, String data, String encoding, boolean append) throws Exception {
        File f = new File(path);
        File parent = f.getParentFile();
        if (parent != null && !parent.exists()) throw noEntry(path);
        byte[] bytes = "utf8".equals(encoding) ? data.getBytes(StandardCharsets.UTF_8)
                : Base64.decode(data, Base64.DEFAULT);
        try (OutputStream out = new FileOutputStream(f, append)) {
            out.write(bytes);
        }
    }

    private void mkdir(String path) throws Exception {
        File f = new File(path);
        if (f.isDirectory()) return;
        if (!f.mkdirs() && !f.isDirectory())
            throw new BridgeException("EACCES", "could not create the folder '" + path + "'");
    }

    private static void deleteRecursively(File f) {
        File[] children = f.listFiles();
        if (children != null) for (File c : children) deleteRecursively(c);
        //noinspection ResultOfMethodCallIgnored
        f.delete();
    }

    private void rename(String from, String to) throws Exception {
        File a = new File(from);
        File b = new File(to);
        if (!a.exists()) throw noEntry(from);
        if (a.renameTo(b)) return;
        // Across volumes (or over an existing file on some file systems): copy, then delete.
        if (a.isDirectory()) throw new BridgeException("EXDEV", "cannot move the folder '" + from + "'");
        copyFile(a, b);
        //noinspection ResultOfMethodCallIgnored
        a.delete();
    }

    private void copyFile(File from, File to) throws Exception {
        if (!from.exists()) throw noEntry(from.getPath());
        try (InputStream in = new FileInputStream(from); OutputStream out = new FileOutputStream(to)) {
            byte[] buffer = new byte[1 << 16];
            int n;
            while ((n = in.read(buffer)) > 0) out.write(buffer, 0, n);
        }
    }

    private static byte[] readAll(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buffer = new byte[1 << 16];
        int n;
        while ((n = in.read(buffer)) > 0) out.write(buffer, 0, n);
        return out.toByteArray();
    }

    /** "/storage/emulated/0/ROMs/snes" -> "primary:ROMs/snes"; "/storage/1234-ABCD/x" -> "1234-ABCD:x". */
    private static String documentIdOf(String path) {
        String primary = Environment.getExternalStorageDirectory().getPath();
        if (path.equals(primary)) return "primary:";
        if (path.startsWith(primary + "/")) return "primary:" + path.substring(primary.length() + 1);
        if (path.startsWith("/storage/")) {
            String rest = path.substring("/storage/".length());
            int slash = rest.indexOf('/');
            return slash < 0 ? rest + ":" : rest.substring(0, slash) + ":" + rest.substring(slash + 1);
        }
        return null;
    }

    /** The reverse: a document or tree id of the external storage provider as a path. */
    private static String pathOfDocumentId(String id) {
        int colon = id.indexOf(':');
        if (colon < 0) return null;
        String volume = id.substring(0, colon);
        String rest = id.substring(colon + 1);
        String root = "primary".equalsIgnoreCase(volume) ? Environment.getExternalStorageDirectory().getPath()
                : "/storage/" + volume;
        return rest.isEmpty() ? root : root + "/" + rest;
    }

    /**
     * The Storage Access Framework address of a ROM (ES-DE's %ROMSAF%), for emulators that open ROMs through the
     * folder access the user gave them: a document inside the ROM folder's tree when the ROM folder is known.
     */
    private String documentUri(String path, String treeRoot) throws Exception {
        String doc = documentIdOf(path);
        if (doc == null) throw new BridgeException("EINVAL", "not on shared storage: " + path);
        String tree = treeRoot.isEmpty() ? null : documentIdOf(treeRoot);
        if (tree != null && path.startsWith(treeRoot))
            return DocumentsContract.buildDocumentUriUsingTree(
                    DocumentsContract.buildTreeDocumentUri(EXTERNAL_DOCS, tree), doc).toString();
        return DocumentsContract.buildDocumentUri(EXTERNAL_DOCS, doc).toString();
    }

    private Uri providerUri(String path) {
        return FileProvider.getUriForFile(activity, activity.getPackageName() + ".files", new File(path));
    }

    // --- HTTP ---------------------------------------------------------------------------------------------------

    private JSONObject httpFetch(JSONObject req) throws Exception {
        String url = req.getString("url");
        String method = req.optString("method", "GET").toUpperCase(Locale.ROOT);
        boolean follow = !"manual".equals(req.optString("redirect", "follow"));
        int timeout = req.optInt("timeoutMs", 60000);
        byte[] body = req.has("body") && !req.isNull("body") ? Base64.decode(req.getString("body"), Base64.DEFAULT)
                : null;
        JSONObject headers = req.optJSONObject("headers");
        String saveTo = req.optString("saveTo", "");

        for (int hop = 0; hop < 8; hop++) {
            HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
            c.setInstanceFollowRedirects(false);
            c.setConnectTimeout(Math.min(timeout, 30000));
            c.setReadTimeout(timeout);
            c.setRequestMethod(method);
            c.setUseCaches(false);
            boolean hasAgent = false;
            if (headers != null) {
                for (Iterator<String> it = headers.keys(); it.hasNext(); ) {
                    String key = it.next();
                    String lower = key.toLowerCase(Locale.ROOT);
                    // Set by the connection itself; a page's own values would break the transfer.
                    if (lower.equals("host") || lower.equals("content-length") || lower.equals("accept-encoding")
                            || lower.equals("connection")) continue;
                    if (lower.equals("user-agent")) hasAgent = true;
                    c.setRequestProperty(key, headers.getString(key));
                }
            }
            if (!hasAgent) c.setRequestProperty("User-Agent", "PlayOut-Android");
            if (body != null && !method.equals("GET") && !method.equals("HEAD")) {
                c.setDoOutput(true);
                c.setFixedLengthStreamingMode(body.length);
                try (OutputStream out = c.getOutputStream()) {
                    out.write(body);
                }
            }
            int status = c.getResponseCode();
            String location = c.getHeaderField("Location");
            if (follow && status >= 300 && status < 400 && status != 304 && location != null) {
                url = new URL(new URL(url), location).toString();
                if (status == 303 || ((status == 301 || status == 302) && method.equals("POST"))) {
                    method = "GET";
                    body = null;
                }
                c.disconnect();
                continue;
            }
            JSONObject outHeaders = new JSONObject();
            for (Map.Entry<String, List<String>> e : c.getHeaderFields().entrySet()) {
                if (e.getKey() == null) continue;
                String lower = e.getKey().toLowerCase(Locale.ROOT);
                // The body arrives decoded: these would describe bytes the page never sees.
                if (lower.equals("content-encoding") || lower.equals("content-length")
                        || lower.equals("transfer-encoding")) continue;
                StringBuilder joined = new StringBuilder();
                for (String v : e.getValue()) {
                    if (joined.length() > 0) joined.append(", ");
                    joined.append(v);
                }
                outHeaders.put(lower, joined.toString());
            }
            String encoded = "";
            InputStream in = null;
            try {
                in = status >= 400 ? c.getErrorStream() : c.getInputStream();
            } catch (IOException ignored) {
                in = c.getErrorStream();
            }
            if (in != null && !method.equals("HEAD")) {
                try (InputStream stream = in) {
                    if (!saveTo.isEmpty() && status >= 200 && status < 300) {
                        try (OutputStream out = new FileOutputStream(saveTo)) {
                            byte[] buffer = new byte[1 << 16];
                            int n;
                            while ((n = stream.read(buffer)) > 0) out.write(buffer, 0, n);
                        }
                    } else encoded = Base64.encodeToString(readAll(stream), Base64.NO_WRAP);
                }
            }
            String statusText = c.getResponseMessage();
            c.disconnect();
            return new JSONObject().put("status", status)
                    .put("statusText", statusText == null ? "" : statusText)
                    .put("url", url).put("headers", outHeaders).put("body", encoded);
        }
        throw new BridgeException("EFAIL", "too many redirects");
    }

    // --- apps -----------------------------------------------------------------------------------------------------

    private List<ResolveInfo> launchables() {
        PackageManager pm = activity.getPackageManager();
        Map<String, ResolveInfo> byPackage = new HashMap<>();
        for (String category : new String[]{Intent.CATEGORY_LEANBACK_LAUNCHER, Intent.CATEGORY_LAUNCHER}) {
            Intent main = new Intent(Intent.ACTION_MAIN).addCategory(category);
            for (ResolveInfo r : pm.queryIntentActivities(main, 0))
                byPackage.put(r.activityInfo.packageName, r);
        }
        return new ArrayList<>(byPackage.values());
    }

    private JSONArray listApps() throws Exception {
        PackageManager pm = activity.getPackageManager();
        JSONArray out = new JSONArray();
        for (ResolveInfo r : launchables()) {
            ApplicationInfo app = r.activityInfo.applicationInfo;
            if (app.packageName.equals(activity.getPackageName())) continue;
            boolean game = (app.flags & ApplicationInfo.FLAG_IS_GAME) != 0;
            if (Build.VERSION.SDK_INT >= 26) game = game || app.category == ApplicationInfo.CATEGORY_GAME;
            JSONObject o = new JSONObject();
            o.put("packageName", app.packageName);
            o.put("label", String.valueOf(app.loadLabel(pm)));
            o.put("isGame", game);
            o.put("system", (app.flags & ApplicationInfo.FLAG_SYSTEM) != 0);
            o.put("activity", app.packageName + "/" + r.activityInfo.name);
            o.put("banner", app.banner != 0 || r.activityInfo.banner != 0);
            try {
                PackageInfo info = pm.getPackageInfo(app.packageName, 0);
                o.put("versionName", info.versionName == null ? "" : info.versionName);
                o.put("firstInstallTime", info.firstInstallTime);
                o.put("lastUpdateTime", info.lastUpdateTime);
            } catch (PackageManager.NameNotFoundException e) {
                o.put("versionName", "").put("firstInstallTime", 0).put("lastUpdateTime", 0);
            }
            out.put(o);
        }
        return out;
    }

    private static Bitmap bitmapOf(Drawable drawable, int width, int height) {
        Bitmap bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(bitmap);
        drawable.setBounds(0, 0, width, height);
        drawable.draw(canvas);
        return bitmap;
    }

    private static void savePng(Bitmap bitmap, File file) throws IOException {
        try (OutputStream out = new FileOutputStream(file)) {
            bitmap.compress(Bitmap.CompressFormat.PNG, 100, out);
        }
    }

    /** The colour an icon mostly is (transparent and near-grey pixels count less), for the cover's background. */
    private static int dominantColor(Bitmap icon) {
        Bitmap small = Bitmap.createScaledBitmap(icon, 24, 24, true);
        float r = 0, g = 0, b = 0, total = 0;
        float[] hsv = new float[3];
        for (int y = 0; y < 24; y++)
            for (int x = 0; x < 24; x++) {
                int c = small.getPixel(x, y);
                if (Color.alpha(c) < 128) continue;
                Color.colorToHSV(c, hsv);
                float weight = 0.15f + hsv[1];
                r += Color.red(c) * weight;
                g += Color.green(c) * weight;
                b += Color.blue(c) * weight;
                total += weight;
            }
        if (total == 0) return Color.rgb(40, 44, 52);
        return Color.rgb((int) (r / total), (int) (g / total), (int) (b / total));
    }

    private static int shade(int color, float factor) {
        return Color.rgb((int) (Color.red(color) * factor), (int) (Color.green(color) * factor),
                (int) (Color.blue(color) * factor));
    }

    /**
     * An app's art for the library: its icon, a 2:3 cover drawn from the icon (Android apps have no box art), and its
     * TV banner as the hero image when it has one.
     */
    private JSONObject appArt(String packageName, String dir) throws Exception {
        PackageManager pm = activity.getPackageManager();
        ApplicationInfo app = pm.getApplicationInfo(packageName, 0);
        File folder = new File(dir);
        mkdir(dir);
        JSONObject out = new JSONObject();

        Bitmap icon = bitmapOf(app.loadIcon(pm), 384, 384);
        File iconFile = new File(folder, "icon.png");
        savePng(icon, iconFile);
        out.put("icon", iconFile.getPath());

        int w = 600, h = 900;
        Bitmap cover = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(cover);
        int base = dominantColor(icon);
        Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG | Paint.FILTER_BITMAP_FLAG);
        paint.setShader(new LinearGradient(0, 0, w, h, shade(base, 0.85f), shade(base, 0.28f),
                Shader.TileMode.CLAMP));
        canvas.drawRect(0, 0, w, h, paint);
        paint.setShader(null);
        // A soft, enlarged copy of the icon behind the sharp one gives the card depth.
        paint.setAlpha(46);
        canvas.drawBitmap(icon, null, new RectF(-150, 0, w + 150, h), paint);
        paint.setAlpha(255);
        float size = 340;
        float left = (w - size) / 2f, top = (h - size) / 2f - 20;
        canvas.drawBitmap(icon, null, new RectF(left, top, left + size, top + size), paint);
        File coverFile = new File(folder, "cover.png");
        savePng(cover, coverFile);
        out.put("cover", coverFile.getPath());

        Drawable banner = app.loadBanner(pm);
        if (banner != null) {
            File heroFile = new File(folder, "hero.png");
            savePng(bitmapOf(banner, 1280, 720), heroFile);
            out.put("hero", heroFile.getPath());
        }
        return out;
    }

    private void launchApp(String packageName) throws Exception {
        PackageManager pm = activity.getPackageManager();
        Intent intent = pm.getLaunchIntentForPackage(packageName);
        if (intent == null) intent = pm.getLeanbackLaunchIntentForPackage(packageName);
        if (intent == null) throw new BridgeException("ENOENT", packageName + " is not installed");
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        startOnUi(intent);
    }

    /** The first of 'package/activity' (or 'package') entries whose package is installed, or null. */
    private Object resolveComponent(JSONArray entries) throws Exception {
        PackageManager pm = activity.getPackageManager();
        for (int i = 0; i < entries.length(); i++) {
            String entry = entries.getString(i);
            String pkg = entry.contains("/") ? entry.substring(0, entry.indexOf('/')) : entry;
            try {
                pm.getPackageInfo(pkg, 0);
                return entry;
            } catch (PackageManager.NameNotFoundException ignored) {
            }
        }
        return null;
    }

    private void startIntent(JSONObject spec) throws Exception {
        Intent intent = new Intent();
        String component = spec.optString("component", "");
        String pkg = null;
        if (!component.isEmpty()) {
            if (component.contains("/")) {
                pkg = component.substring(0, component.indexOf('/'));
                String cls = component.substring(component.indexOf('/') + 1);
                if (cls.startsWith(".")) cls = pkg + cls;
                intent.setComponent(new ComponentName(pkg, cls));
            } else {
                pkg = component;
                Intent launch = activity.getPackageManager().getLaunchIntentForPackage(pkg);
                if (launch == null) throw new BridgeException("ENOENT", pkg + " is not installed");
                intent = launch;
            }
        }
        if (spec.has("action")) intent.setAction(spec.getString("action"));
        String data = spec.optString("data", "");
        String mime = spec.optString("mimeType", "");
        if (!data.isEmpty()) {
            Uri uri = data.startsWith("/") ? Uri.fromFile(new File(data)) : Uri.parse(data);
            if (mime.isEmpty()) intent.setData(uri);
            else intent.setDataAndType(uri, mime);
        } else if (!mime.isEmpty()) intent.setType(mime);
        JSONArray categories = spec.optJSONArray("categories");
        if (categories != null)
            for (int i = 0; i < categories.length(); i++) intent.addCategory(categories.getString(i));
        int flags = Intent.FLAG_ACTIVITY_NEW_TASK;
        JSONArray names = spec.optJSONArray("flags");
        if (names != null)
            for (int i = 0; i < names.length(); i++) {
                switch (names.getString(i)) {
                    case "ACTIVITY_CLEAR_TASK":
                        flags |= Intent.FLAG_ACTIVITY_CLEAR_TASK;
                        break;
                    case "ACTIVITY_CLEAR_TOP":
                        flags |= Intent.FLAG_ACTIVITY_CLEAR_TOP;
                        break;
                    case "ACTIVITY_NO_HISTORY":
                        flags |= Intent.FLAG_ACTIVITY_NO_HISTORY;
                        break;
                    default:
                }
            }
        boolean grant = spec.optBoolean("grantRead", false);
        if (grant) flags |= Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
        intent.addFlags(flags);
        JSONArray extras = spec.optJSONArray("extras");
        if (extras != null)
            for (int i = 0; i < extras.length(); i++) {
                JSONObject e = extras.getJSONObject(i);
                String name = e.getString("name");
                switch (e.optString("type", "string")) {
                    case "boolean":
                        intent.putExtra(name, e.getBoolean("value"));
                        break;
                    case "int":
                        intent.putExtra(name, e.getInt("value"));
                        break;
                    case "stringArray": {
                        JSONArray values = e.getJSONArray("value");
                        String[] array = new String[values.length()];
                        for (int j = 0; j < array.length; j++) array[j] = values.getString(j);
                        intent.putExtra(name, array);
                        break;
                    }
                    default: {
                        String value = e.getString("value");
                        intent.putExtra(name, value);
                        // A content:// address in an extra is not covered by the intent's grant flags.
                        if (grant && pkg != null && value.startsWith("content://" + activity.getPackageName()))
                            activity.grantUriPermission(pkg, Uri.parse(value),
                                    Intent.FLAG_GRANT_READ_URI_PERMISSION);
                    }
                }
            }
        startOnUi(intent);
    }

    /** startActivity on the UI thread, with its failure (no such activity, not exported) reported to the caller. */
    private void startOnUi(final Intent intent) throws Exception {
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        final Exception[] failure = new Exception[1];
        final Object lock = new Object();
        final boolean[] done = {false};
        activity.runOnUiThread(() -> {
            try {
                activity.startActivity(intent);
            } catch (Exception e) {
                failure[0] = e;
            }
            synchronized (lock) {
                done[0] = true;
                lock.notifyAll();
            }
        });
        synchronized (lock) {
            long deadline = System.currentTimeMillis() + 5000;
            while (!done[0] && System.currentTimeMillis() < deadline) lock.wait(200);
        }
        if (failure[0] != null)
            throw new BridgeException("ENOENT", "no activity could be started ("
                    + failure[0].getClass().getSimpleName() + ": " + failure[0].getMessage() + ")");
    }

    // --- system ---------------------------------------------------------------------------------------------------

    private JSONObject info() throws Exception {
        PackageInfo me = activity.getPackageManager().getPackageInfo(activity.getPackageName(), 0);
        boolean tv = activity.getPackageManager().hasSystemFeature(PackageManager.FEATURE_LEANBACK);
        return new JSONObject()
                .put("version", me.versionName)
                .put("sdkInt", Build.VERSION.SDK_INT)
                .put("model", Build.MODEL)
                .put("manufacturer", Build.MANUFACTURER)
                .put("filesDir", activity.getFilesDir().getPath())
                .put("cacheDir", activity.getCacheDir().getPath())
                .put("externalDir", Environment.getExternalStorageDirectory().getPath())
                .put("tv", tv)
                .put("locale", Locale.getDefault().toLanguageTag());
    }

    private JSONObject status() throws Exception {
        JSONObject out = new JSONObject();

        Intent battery = activity.registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
        if (battery != null && battery.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true)) {
            int level = battery.getIntExtra(BatteryManager.EXTRA_LEVEL, -1);
            int scale = battery.getIntExtra(BatteryManager.EXTRA_SCALE, 100);
            int state = battery.getIntExtra(BatteryManager.EXTRA_STATUS, -1);
            out.put("battery", new JSONObject().put("present", true)
                    .put("percent", level < 0 ? 0 : Math.round(level * 100f / Math.max(1, scale)))
                    .put("charging", state == BatteryManager.BATTERY_STATUS_CHARGING
                            || state == BatteryManager.BATTERY_STATUS_FULL));
        } else out.put("battery", JSONObject.NULL);

        JSONObject network = new JSONObject().put("connected", false).put("kind", "none");
        try {
            ConnectivityManager cm = (ConnectivityManager) activity.getSystemService(Context.CONNECTIVITY_SERVICE);
            Network active = cm == null ? null : cm.getActiveNetwork();
            NetworkCapabilities caps = active == null ? null : cm.getNetworkCapabilities(active);
            if (caps != null) {
                boolean ethernet = caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET);
                network.put("connected", true).put("kind", ethernet ? "ethernet" : "wifi");
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
                    WifiManager wifi = (WifiManager) activity.getApplicationContext()
                            .getSystemService(Context.WIFI_SERVICE);
                    WifiInfo wi = wifi == null ? null : wifi.getConnectionInfo();
                    if (wi != null) network.put("signal", WifiManager.calculateSignalLevel(wi.getRssi(), 101));
                }
            }
        } catch (Exception e) {
            Log.w(TAG, "network status", e);
        }
        out.put("network", network);

        JSONObject bluetooth = new JSONObject().put("available", false).put("on", false);
        try {
            BluetoothAdapter adapter = BluetoothAdapter.getDefaultAdapter();
            if (adapter != null) bluetooth.put("available", true).put("on", adapter.isEnabled());
        } catch (Exception ignored) {
        }
        out.put("bluetooth", bluetooth);

        AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
        if (audio != null) {
            int max = Math.max(1, audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC));
            int now = audio.getStreamVolume(AudioManager.STREAM_MUSIC);
            out.put("volume", new JSONObject().put("level", Math.round(now * 100f / max))
                    .put("muted", audio.isStreamMute(AudioManager.STREAM_MUSIC) || now == 0));
        } else out.put("volume", JSONObject.NULL);

        try {
            float own = activity.getWindow().getAttributes().screenBrightness;
            int system = Settings.System.getInt(activity.getContentResolver(), Settings.System.SCREEN_BRIGHTNESS);
            out.put("brightness", own >= 0 ? Math.round(own * 100) : Math.round(system * 100f / 255f));
        } catch (Exception e) {
            out.put("brightness", JSONObject.NULL);
        }

        ActivityManager am = (ActivityManager) activity.getSystemService(Context.ACTIVITY_SERVICE);
        if (am != null) {
            ActivityManager.MemoryInfo mem = new ActivityManager.MemoryInfo();
            am.getMemoryInfo(mem);
            out.put("memoryTotalMb", mem.totalMem / (1024 * 1024));
            out.put("memoryUsedMb", (mem.totalMem - mem.availMem) / (1024 * 1024));
        } else out.put("memoryTotalMb", JSONObject.NULL).put("memoryUsedMb", JSONObject.NULL);
        return out;
    }

    private void setVolume(int percent) {
        AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
        if (audio == null) return;
        int max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC);
        audio.setStreamVolume(AudioManager.STREAM_MUSIC,
                Math.round(Math.max(0, Math.min(100, percent)) * max / 100f), 0);
    }

    private void setMuted(boolean muted) {
        AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
        if (audio == null) return;
        audio.adjustStreamVolume(AudioManager.STREAM_MUSIC,
                muted ? AudioManager.ADJUST_MUTE : AudioManager.ADJUST_UNMUTE, 0);
    }

    /** PlayOut's own window brightness (an app cannot change the system's without a special permission). */
    private void setBrightness(final int percent) {
        activity.runOnUiThread(() -> {
            WindowManager.LayoutParams params = activity.getWindow().getAttributes();
            params.screenBrightness = Math.max(0.01f, Math.min(1f, percent / 100f));
            activity.getWindow().setAttributes(params);
        });
    }

    private void openSettings(String page) throws Exception {
        String action;
        switch (page) {
            case "bluetooth":
            case "gamepad":
                action = Settings.ACTION_BLUETOOTH_SETTINGS;
                break;
            case "wifi":
                action = Settings.ACTION_WIFI_SETTINGS;
                break;
            case "sound":
                action = Settings.ACTION_SOUND_SETTINGS;
                break;
            case "display":
                action = Settings.ACTION_DISPLAY_SETTINGS;
                break;
            case "power":
                action = Settings.ACTION_BATTERY_SAVER_SETTINGS;
                break;
            default:
                action = Settings.ACTION_SETTINGS;
        }
        try {
            startOnUi(new Intent(action));
        } catch (BridgeException e) {
            startOnUi(new Intent(Settings.ACTION_SETTINGS));
        }
    }

    /** A folder opens in the device's file manager, a file in an app that handles its type. */
    private void openPath(String path) throws Exception {
        File f = new File(path);
        if (!f.exists()) throw noEntry(path);
        Intent intent = new Intent(Intent.ACTION_VIEW);
        if (f.isDirectory()) {
            String doc = documentIdOf(path);
            if (doc == null) throw new BridgeException("EINVAL", "This folder is inside PlayOut's own storage.");
            intent.setDataAndType(DocumentsContract.buildDocumentUri(EXTERNAL_DOCS, doc),
                    DocumentsContract.Document.MIME_TYPE_DIR);
        } else {
            String ext = MimeTypeMap.getFileExtensionFromUrl(Uri.fromFile(f).toString());
            String mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext == null ? "" : ext);
            intent.setDataAndType(providerUri(path), mime == null ? "*/*" : mime);
            intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        }
        startOnUi(intent);
    }

    boolean hasStorageAccess() {
        if (Build.VERSION.SDK_INT >= 30) return Environment.isExternalStorageManager();
        return activity.checkSelfPermission(android.Manifest.permission.WRITE_EXTERNAL_STORAGE)
                == PackageManager.PERMISSION_GRANTED;
    }

    void requestStorageAccess() {
        activity.runOnUiThread(() -> {
            if (Build.VERSION.SDK_INT >= 30) {
                try {
                    activity.startActivityForResult(
                            new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                                    Uri.parse("package:" + activity.getPackageName())),
                            MainActivity.REQUEST_STORAGE);
                } catch (Exception e) {
                    activity.startActivityForResult(
                            new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
                            MainActivity.REQUEST_STORAGE);
                }
            } else {
                activity.requestPermissions(new String[]{android.Manifest.permission.READ_EXTERNAL_STORAGE,
                        android.Manifest.permission.WRITE_EXTERNAL_STORAGE}, MainActivity.REQUEST_STORAGE);
            }
        });
    }

    private JSONArray volumes() throws Exception {
        JSONArray out = new JSONArray();
        List<File> roots = new ArrayList<>();
        List<String> labels = new ArrayList<>();
        StorageManager sm = (StorageManager) activity.getSystemService(Context.STORAGE_SERVICE);
        if (sm != null && Build.VERSION.SDK_INT >= 30) {
            for (StorageVolume v : sm.getStorageVolumes()) {
                File dir = v.getDirectory();
                if (dir == null) continue;
                roots.add(dir);
                labels.add(v.getDescription(activity));
            }
        }
        if (roots.isEmpty()) {
            roots.add(Environment.getExternalStorageDirectory());
            labels.add("Internal storage");
        }
        for (int i = 0; i < roots.size(); i++) {
            try {
                StatFs fs = new StatFs(roots.get(i).getPath());
                out.put(new JSONObject().put("path", roots.get(i).getPath()).put("label", labels.get(i))
                        .put("totalBytes", fs.getTotalBytes()).put("freeBytes", fs.getAvailableBytes())
                        .put("removable", i > 0));
            } catch (Exception ignored) {
            }
        }
        return out;
    }

    private String clipboardText() {
        final String[] text = {""};
        final Object lock = new Object();
        final boolean[] done = {false};
        activity.runOnUiThread(() -> {
            try {
                ClipboardManager cm = (ClipboardManager) activity.getSystemService(Context.CLIPBOARD_SERVICE);
                ClipData clip = cm == null ? null : cm.getPrimaryClip();
                if (clip != null && clip.getItemCount() > 0)
                    text[0] = String.valueOf(clip.getItemAt(0).coerceToText(activity)).trim();
            } catch (Exception ignored) {
            }
            synchronized (lock) {
                done[0] = true;
                lock.notifyAll();
            }
        });
        synchronized (lock) {
            try {
                if (!done[0]) lock.wait(1000);
            } catch (InterruptedException ignored) {
            }
        }
        return text[0].length() > 2048 ? text[0].substring(0, 2048) : text[0];
    }

    // --- pickers ----------------------------------------------------------------------------------------------------

    private void openPicker(int id, String method, String argsJson) {
        if (pendingPicker >= 0) deliverValue(pendingPicker, null);
        pendingPicker = -1;
        try {
            switch (method) {
                case "dialog.pickFolder": {
                    pendingPicker = id;
                    activity.startActivityForResult(new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE),
                            MainActivity.REQUEST_PICK_FOLDER);
                    break;
                }
                case "dialog.pickFile": {
                    pendingPicker = id;
                    Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE)
                            .setType("*/*");
                    activity.startActivityForResult(intent, MainActivity.REQUEST_PICK_FILE);
                    break;
                }
                case "dialog.pickApp":
                    pickApp(id, new JSONArray(argsJson).optString(0, ""));
                    break;
                default:
                    deliverError(id, "ENOSYS", "unknown native method " + method);
            }
        } catch (Exception e) {
            pendingPicker = -1;
            deliverError(id, "EFAIL", "The picker could not be opened: " + e.getMessage());
        }
    }

    /** "Add an app": every launchable app by name; the answer is 'android-app://<package>'. */
    private void pickApp(final int id, String title) {
        final PackageManager pm = activity.getPackageManager();
        final List<ResolveInfo> apps = launchables();
        final List<String[]> rows = new ArrayList<>();
        for (ResolveInfo r : apps) {
            String pkg = r.activityInfo.packageName;
            if (pkg.equals(activity.getPackageName())) continue;
            rows.add(new String[]{String.valueOf(r.activityInfo.applicationInfo.loadLabel(pm)), pkg});
        }
        Collections.sort(rows, (x, y) -> x[0].compareToIgnoreCase(y[0]));
        CharSequence[] labels = new CharSequence[rows.size()];
        for (int i = 0; i < labels.length; i++) labels[i] = rows.get(i)[0];
        new AlertDialog.Builder(activity)
                .setTitle(R.string.pick_app_title)
                .setItems(labels, (d, which) -> deliverValue(id, "android-app://" + rows.get(which)[1]))
                .setOnCancelListener(d -> deliverValue(id, null))
                .setNegativeButton(android.R.string.cancel, (d, w) -> deliverValue(id, null))
                .show();
    }

    void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == MainActivity.REQUEST_STORAGE) {
            emit("storage", new JSONObject());
            return;
        }
        if (requestCode != MainActivity.REQUEST_PICK_FOLDER && requestCode != MainActivity.REQUEST_PICK_FILE)
            return;
        final int id = pendingPicker;
        pendingPicker = -1;
        if (id < 0) return;
        Uri uri = resultCode == Activity.RESULT_OK && data != null ? data.getData() : null;
        if (uri == null) {
            deliverValue(id, null);
            return;
        }
        try {
            if (requestCode == MainActivity.REQUEST_PICK_FOLDER) {
                String path = EXTERNAL_DOCS.equals(uri.getAuthority())
                        ? pathOfDocumentId(DocumentsContract.getTreeDocumentId(uri)) : null;
                if (path == null)
                    deliverError(id, "EINVAL",
                            "Choose a folder on the device's own storage or its SD card.");
                else deliverValue(id, path);
                return;
            }
            String path = EXTERNAL_DOCS.equals(uri.getAuthority())
                    ? pathOfDocumentId(DocumentsContract.getDocumentId(uri)) : null;
            if (path != null) {
                deliverValue(id, path);
                return;
            }
            // A file of another provider (Downloads, a cloud app): PlayOut works on a copy in its cache.
            final Uri source = uri;
            workers.execute(() -> {
                try {
                    String name = source.getLastPathSegment() == null ? "picked" : source.getLastPathSegment();
                    name = name.substring(name.lastIndexOf('/') + 1).replaceAll("[^A-Za-z0-9._-]", "_");
                    File dir = new File(activity.getCacheDir(), "picked");
                    mkdir(dir.getPath());
                    File copy = new File(dir, System.currentTimeMillis() + "-" + name);
                    try (InputStream in = activity.getContentResolver().openInputStream(source);
                         OutputStream out = new FileOutputStream(copy)) {
                        if (in == null) throw new IOException("the file could not be opened");
                        byte[] buffer = new byte[1 << 16];
                        int n;
                        while ((n = in.read(buffer)) > 0) out.write(buffer, 0, n);
                    }
                    deliverValue(id, copy.getPath());
                } catch (Exception e) {
                    deliverError(id, "EFAIL", "The file could not be read: " + e.getMessage());
                }
            });
        } catch (Exception e) {
            deliverError(id, "EFAIL", String.valueOf(e.getMessage()));
        }
    }
}
