package dev.mixtapes;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.os.Bundle;
import android.util.Log;
import android.webkit.CookieManager;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;

/**
 * Google's sign-in page in a WebView. Once music.youtube.com loads with a
 * SAPISID cookie, the cookies and the user agent go to the native side,
 * which logs in with them as the desktop sign-in window does.
 */
public class LoginActivity extends Activity {
    private static final String TAG = "Mixtapes";
    private static final String LOGIN_URL = "https://accounts.google.com/ServiceLogin?ltmpl=music&service=youtube&uilel=3&passive=true&continue=https%3A%2F%2Fmusic.youtube.com%2Flibrary";
    // Events for nativeLoginEvent, matched in the Rust side.
    private static final int SIGNED_IN = 0, CLOSED = 1;

    private static String cookie = "", userAgent = "";
    private boolean done;

    /** Implemented in Rust, registered at startup. */
    private static native void nativeLoginEvent(int event);

    /** Called from native code. */
    public static void open(Context context) {
        context.startActivity(new Intent(context, LoginActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }

    /** Called from native code once nativeLoginEvent reported SIGNED_IN: {cookie, user agent}. */
    public static String[] takeSession() {
        String[] session = {cookie, userAgent};
        cookie = "";
        return session;
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        CookieManager cookies = CookieManager.getInstance();
        // A fresh sign-in every time. The app keeps its own copy of the session.
        cookies.removeAllCookies(null);
        cookies.setAcceptCookie(true);

        WebView web = new WebView(this);
        cookies.setAcceptThirdPartyCookies(web, true);
        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        // Google refuses sign-in to agents marked as an embedded WebView.
        settings.setUserAgentString(settings.getUserAgentString().replace("; wv)", ")"));
        userAgent = settings.getUserAgentString();
        web.setWebViewClient(new WebViewClient() {
            @Override
            public void onPageStarted(WebView view, String url, Bitmap favicon) {
                check(url);
            }

            @Override
            public void onPageFinished(WebView view, String url) {
                check(url);
            }
        });

        FrameLayout root = new FrameLayout(this);
        root.setFitsSystemWindows(true);
        root.addView(web);
        setContentView(root);
        web.loadUrl(LOGIN_URL);
    }

    private void check(String url) {
        if (done || url == null || !url.startsWith("https://music.youtube.com")) return;
        String found = CookieManager.getInstance().getCookie("https://music.youtube.com");
        if (found == null || !found.contains("SAPISID")) return;
        done = true;
        cookie = found;
        CookieManager.getInstance().removeAllCookies(null);
        Log.i(TAG, "sign-in page reached YouTube Music with a session");
        nativeLoginEvent(SIGNED_IN);
        finish();
    }

    @Override
    protected void onDestroy() {
        if (!done) nativeLoginEvent(CLOSED);
        super.onDestroy();
    }
}
