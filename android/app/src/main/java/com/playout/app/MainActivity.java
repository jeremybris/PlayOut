package com.playout.app;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.webkit.ConsoleMessage;
import android.webkit.MimeTypeMap;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import androidx.webkit.WebViewAssetLoader;

import org.json.JSONObject;

import java.io.File;
import java.io.FileInputStream;
import java.util.HashMap;
import java.util.Map;

/**
 * PlayOut for Android's only screen: a full-screen WebView showing PlayOut's own interface (the same renderer as on
 * Windows, bundled in assets/www), with {@link PlayOutBridge} standing in for what Electron's main process and
 * Windows provide there (files, HTTP, installed apps, intents, system status).
 */
public class MainActivity extends Activity {
    static final String TAG = "PlayOut";
    /** The page's origin: a secure https origin served from the APK's assets (no network involved). */
    static final String ORIGIN = "https://appassets.androidplatform.net";
    static final String START_URL = ORIGIN + "/assets/www/index.html";
    static final int REQUEST_PICK_FOLDER = 1;
    static final int REQUEST_PICK_FILE = 2;
    static final int REQUEST_STORAGE = 3;

    private WebView webView;
    private PlayOutBridge bridge;
    /** The controllers, read here and sent to the page as state: a D-pad press is never also an arrow key. */
    private PadReader pads;
    private BroadcastReceiver packageReceiver;
    private BroadcastReceiver statusReceiver;

    @SuppressLint("SetJavaScriptEnabled")
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        if (BuildConfig.DEBUG) WebView.setWebContentsDebuggingEnabled(true);

        webView = new WebView(this);
        webView.setBackgroundColor(Color.rgb(0x11, 0x11, 0x11));
        webView.setOverScrollMode(View.OVER_SCROLL_NEVER);
        webView.setVerticalScrollBarEnabled(false);
        webView.setHorizontalScrollBarEnabled(false);
        // A long press must not start Android's text selection over the console UI.
        webView.setOnLongClickListener(v -> true);
        webView.setHapticFeedbackEnabled(false);
        setContentView(webView);

        WebSettings settings = webView.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setDatabaseEnabled(true);
        settings.setMediaPlaybackRequiresUserGesture(false);
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setSupportZoom(false);
        settings.setTextZoom(100);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_ALWAYS_ALLOW);

        bridge = new PlayOutBridge(this, webView);
        webView.addJavascriptInterface(bridge, "PlayOutNative");
        pads = new PadReader(this, bridge);

        final WebViewAssetLoader assets = new WebViewAssetLoader.Builder()
                .addPathHandler("/assets/", new WebViewAssetLoader.AssetsPathHandler(this))
                .build();
        final File mediaDir = new File(bridge.userDataDir(), "media");

        webView.setWebViewClient(new WebViewClient() {
            @Override
            public WebResourceResponse shouldInterceptRequest(WebView view, WebResourceRequest request) {
                Uri url = request.getUrl();
                // media://cache/<game>/<file>: PlayOut's image cache (main/scrapers/image-cache.ts).
                if ("media".equals(url.getScheme())) return serveMedia(mediaDir, url);
                return assets.shouldInterceptRequest(url);
            }

            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                Uri url = request.getUrl();
                // The page never navigates away: a link opens in the browser (or the app that handles it).
                if (url.toString().startsWith(ORIGIN + "/")) return false;
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, url).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                } catch (Exception e) {
                    Log.w(TAG, "no app opens " + url, e);
                }
                return true;
            }
        });
        webView.setWebChromeClient(new WebChromeClient() {
            @Override
            public boolean onConsoleMessage(ConsoleMessage message) {
                String line = message.message();
                switch (message.messageLevel()) {
                    case ERROR:
                        Log.e(TAG, line + " (" + message.sourceId() + ":" + message.lineNumber() + ")");
                        break;
                    case WARNING:
                        Log.w(TAG, line);
                        break;
                    default:
                        Log.i(TAG, line);
                }
                return true;
            }
        });

        registerReceivers();
        webView.loadUrl(START_URL);
        webView.requestFocus();
        askForStorageOnce();
    }

    /** A cached image, only from inside the media folder (the URL's path never leaves it). */
    private WebResourceResponse serveMedia(File mediaDir, Uri url) {
        try {
            if (!"cache".equals(url.getHost())) return notFound();
            File file = new File(mediaDir, url.getPath() == null ? "" : url.getPath()).getCanonicalFile();
            if (!file.getPath().startsWith(mediaDir.getCanonicalPath() + File.separator) || !file.isFile())
                return notFound();
            String ext = MimeTypeMap.getFileExtensionFromUrl(file.getName());
            String mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext == null ? "" : ext.toLowerCase());
            Map<String, String> headers = new HashMap<>();
            headers.put("Cache-Control", "public, max-age=31536000, immutable");
            headers.put("Access-Control-Allow-Origin", "*");
            WebResourceResponse response = new WebResourceResponse(
                    mime == null ? "application/octet-stream" : mime, null, new FileInputStream(file));
            response.setResponseHeaders(headers);
            return response;
        } catch (Exception e) {
            return notFound();
        }
    }

    private static WebResourceResponse notFound() {
        WebResourceResponse response = new WebResourceResponse("text/plain", "utf-8", null);
        response.setStatusCodeAndReasonPhrase(404, "Not Found");
        return response;
    }

    private void registerReceivers() {
        packageReceiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                bridge.emit("packages", new JSONObject());
            }
        };
        IntentFilter packages = new IntentFilter();
        packages.addAction(Intent.ACTION_PACKAGE_ADDED);
        packages.addAction(Intent.ACTION_PACKAGE_REMOVED);
        packages.addAction(Intent.ACTION_PACKAGE_REPLACED);
        packages.addDataScheme("package");
        statusReceiver = new BroadcastReceiver() {
            private long last;

            @Override
            public void onReceive(Context context, Intent intent) {
                // The battery reports every few seconds while charging: at most one push every two.
                long now = System.currentTimeMillis();
                if (now - last < 2000) return;
                last = now;
                bridge.emit("status", new JSONObject());
            }
        };
        IntentFilter status = new IntentFilter();
        status.addAction(Intent.ACTION_BATTERY_CHANGED);
        status.addAction("android.media.VOLUME_CHANGED_ACTION");
        status.addAction("android.net.conn.CONNECTIVITY_CHANGE");
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(packageReceiver, packages, Context.RECEIVER_EXPORTED);
            registerReceiver(statusReceiver, status, Context.RECEIVER_EXPORTED);
        } else {
            registerReceiver(packageReceiver, packages);
            registerReceiver(statusReceiver, status);
        }
    }

    /** The first start explains why Android's "All files access" page is about to open; Settings offers it later. */
    private void askForStorageOnce() {
        final SharedPreferences prefs = getSharedPreferences("playout", MODE_PRIVATE);
        if (bridge.hasStorageAccess() || prefs.getBoolean("storageAsked", false)) return;
        prefs.edit().putBoolean("storageAsked", true).apply();
        new AlertDialog.Builder(this)
                .setTitle(R.string.storage_title)
                .setMessage(R.string.storage_message)
                .setPositiveButton(R.string.storage_allow, (d, w) -> bridge.requestStorageAccess())
                .setNegativeButton(R.string.storage_later, null)
                .show();
    }

    private void immersive() {
        if (Build.VERSION.SDK_INT >= 30) {
            getWindow().setDecorFitsSystemWindows(false);
            WindowInsetsController controller = getWindow().getInsetsController();
            if (controller != null) {
                controller.hide(WindowInsets.Type.systemBars());
                controller.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
            }
        } else {
            getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                    | View.SYSTEM_UI_FLAG_FULLSCREEN | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_LAYOUT_STABLE | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION);
        }
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) immersive();
    }

    @Override
    protected void onResume() {
        super.onResume();
        webView.onResume();
        immersive();
        pads.start();
        bridge.emit("resume", new JSONObject());
    }

    @Override
    protected void onPause() {
        bridge.emit("pause", new JSONObject());
        pads.stop();
        webView.onPause();
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        try {
            unregisterReceiver(packageReceiver);
            unregisterReceiver(statusReceiver);
        } catch (Exception ignored) {
        }
        bridge.shutdown();
        webView.destroy();
        super.onDestroy();
    }

    /** Back is the interface's own Back (it closes a panel, leaves a screen); the page decides what it means. */
    @SuppressWarnings("deprecation")
    @Override
    public void onBackPressed() {
        bridge.emit("back", new JSONObject());
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (pads.onKey(event)) return true;
        return super.dispatchKeyEvent(event);
    }

    @Override
    public boolean dispatchGenericMotionEvent(MotionEvent event) {
        if (pads.onMotion(event)) return true;
        return super.dispatchGenericMotionEvent(event);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        // Home pressed while PlayOut is the home app: PlayOut is already in front.
        setIntent(intent);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        bridge.onActivityResult(requestCode, resultCode, data);
    }
}
