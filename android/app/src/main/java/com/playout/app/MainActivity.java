package com.playout.app;

import android.app.Activity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Bundle;
import android.util.Log;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.webkit.ConsoleMessage;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import androidx.webkit.WebViewAssetLoader;

import java.io.File;

/**
 * PlayOut for Android: one full-screen WebView showing the same renderer as the desktop app (assets/web, built by
 * `npm run build:android-web`), served from https://appassets.androidplatform.net/ so it is a secure origin. Everything
 * the page cannot do itself goes through {@link Bridge} (window.PlayOutAndroid). Controllers are read here and sent
 * to the page as state ({@link PadReader}), so a D-pad press is never also an arrow key.
 */
public class MainActivity extends Activity {
    static final String TAG = "PlayOut";
    static final String ORIGIN = "https://appassets.androidplatform.net/";

    private WebView web;
    private Bridge bridge;
    private PadReader pads;
    private SystemWatcher watcher;
    private WebViewAssetLoader assets;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        File mediaDir = new File(getFilesDir(), "media");
        //noinspection ResultOfMethodCallIgnored
        mediaDir.mkdirs();

        web = new WebView(this);
        web.setBackgroundColor(0xFF0B0B0F);
        web.setOverScrollMode(View.OVER_SCROLL_NEVER);
        web.setVerticalScrollBarEnabled(false);
        web.setHorizontalScrollBarEnabled(false);
        web.setFocusable(true);
        web.setFocusableInTouchMode(true);
        setContentView(web, new ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setMediaPlaybackRequiresUserGesture(false);
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setSupportZoom(false);
        settings.setBuiltInZoomControls(false);
        settings.setTextZoom(100);

        bridge = new Bridge(this, web, mediaDir);
        pads = new PadReader(this, bridge);
        watcher = new SystemWatcher(this, bridge);

        assets = new WebViewAssetLoader.Builder()
                .addPathHandler("/appicon/", new AppArt.Handler(this, AppArt.ICON))
                .addPathHandler("/appcover/", new AppArt.Handler(this, AppArt.COVER))
                .addPathHandler("/apphero/", new AppArt.Handler(this, AppArt.HERO))
                .addPathHandler("/media/", new WebFiles.MediaHandler(mediaDir))
                .addPathHandler("/", new WebFiles.AssetHandler(getAssets(), "web"))
                .build();

        web.setWebViewClient(new WebViewClient() {
            @Override
            public WebResourceResponse shouldInterceptRequest(WebView view, WebResourceRequest request) {
                return assets.shouldInterceptRequest(request.getUrl());
            }

            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                Uri url = request.getUrl();
                if (url.toString().startsWith(ORIGIN)) return false;
                // Any other link (a store page, the releases page) opens in the browser, never inside PlayOut.
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, url).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                } catch (Exception e) {
                    Log.w(TAG, "cannot open " + url, e);
                }
                return true;
            }
        });
        web.setWebChromeClient(new WebChromeClient() {
            @Override
            public boolean onConsoleMessage(ConsoleMessage message) {
                Log.i(TAG, message.message() + " (" + message.sourceId() + ":" + message.lineNumber() + ")");
                return true;
            }
        });
        web.addJavascriptInterface(bridge, "PlayOutAndroid");
        web.loadUrl(ORIGIN + "index.html");
        web.requestFocus();
        immersive();
    }

    /** Hide the status and navigation bars; a swipe from the edge shows them for a moment. */
    private void immersive() {
        getWindow().getDecorView().setSystemUiVisibility(
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) immersive();
    }

    @Override
    protected void onResume() {
        super.onResume();
        web.onResume();
        pads.start();
        watcher.start();
        bridge.emit("resume", "{\"at\":" + System.currentTimeMillis() + "}");
    }

    @Override
    protected void onPause() {
        bridge.emit("pause", "{\"at\":" + System.currentTimeMillis() + "}");
        pads.stop();
        watcher.stop();
        web.onPause();
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        bridge.shutdown();
        web.destroy();
        super.onDestroy();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        // Home pressed while PlayOut is the home app: nothing to do, PlayOut is already in front.
        setIntent(intent);
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (pads.onKey(event)) return true;
        if (event.getKeyCode() == KeyEvent.KEYCODE_BACK) {
            // Back never closes PlayOut: it is the page's "back" (close a dialog, leave a screen).
            if (event.getAction() == KeyEvent.ACTION_UP) bridge.emit("back", "{}");
            return true;
        }
        return super.dispatchKeyEvent(event);
    }

    @Override
    public boolean dispatchGenericMotionEvent(MotionEvent event) {
        if (pads.onMotion(event)) return true;
        return super.dispatchGenericMotionEvent(event);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        bridge.onActivityResult(requestCode, resultCode, data);
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        boolean granted = grantResults.length > 0 && grantResults[0] == PackageManager.PERMISSION_GRANTED;
        bridge.onPermissionResult(requestCode, granted);
    }
}
