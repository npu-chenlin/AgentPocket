package com.local.kimiapp;

import android.Manifest;
import android.app.AlertDialog;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.DownloadManager;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.Context;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.graphics.Rect;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.LayerDrawable;
import android.graphics.drawable.RippleDrawable;
import android.content.res.ColorStateList;
import android.net.Uri;
import android.os.Bundle;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.text.TextUtils;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.ViewConfiguration;
import android.view.animation.OvershootInterpolator;
import android.webkit.CookieManager;
import android.webkit.HttpAuthHandler;
import android.webkit.PermissionRequest;
import android.webkit.JavascriptInterface;
import android.webkit.ValueCallback;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.ImageButton;
import android.widget.ImageView;
import android.widget.ProgressBar;
import android.widget.RadioButton;
import android.widget.RadioGroup;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;
import android.widget.Button;

import androidx.activity.ComponentActivity;
import androidx.activity.OnBackPressedCallback;
import androidx.activity.result.ActivityResultLauncher;
import androidx.core.view.WindowInsetsControllerCompat;
import androidx.recyclerview.widget.ItemTouchHelper;
import androidx.recyclerview.widget.LinearLayoutManager;
import androidx.recyclerview.widget.RecyclerView;

import com.journeyapps.barcodescanner.ScanContract;
import com.journeyapps.barcodescanner.ScanOptions;

import com.petterp.floatingx.assist.FxAdsorbDirection;
import com.petterp.floatingx.assist.FxGravity;
import com.petterp.floatingx.assist.helper.FxScopeHelper;

import java.io.IOException;
import com.petterp.floatingx.listener.IFxTouchListener;
import com.petterp.floatingx.listener.control.IFxScopeControl;
import com.petterp.floatingx.view.IFxInternalHelper;

import com.local.kimiapp.face.GrokFaceState;
import com.local.kimiapp.face.GrokFaceView;

import java.io.IOException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.TimeUnit;

import java.util.regex.Matcher;
import java.util.regex.Pattern;

import okhttp3.Call;
import okhttp3.Callback;
import okhttp3.MediaType;
import okhttp3.OkHttpClient;
import okhttp3.Request;
import okhttp3.RequestBody;
import okhttp3.Response;

import org.json.JSONArray;
import org.json.JSONObject;

public class MainActivity extends ComponentActivity {
    public static volatile boolean isVisible = false;
    public static final String EXTRA_SHOW_CONFIG = "show_connection_config";
    public static final String EXTRA_SHOW_SESSIONS = "show_busy_sessions";
    public static final String EXTRA_SERVER_ID = "open_server_id";
    public static final String EXTRA_SESSION_ID = "open_session_id";
    public static final String EXTRA_UPDATE_URL = "update_download_url";
    public static final String EXTRA_UPDATE_NAME = "update_download_name";
    private static final String OFFICIAL_UPDATE_PATH = "/npu-chenlin/AgentPocket/releases/download/";
    private static final int FILE_CHOOSER = 42;
    private static final String NOTIFICATION_CHANNEL = "kimi_tasks";
    private WebView webView;
    private ProgressBar progress;
    private GrokFaceView faceView;
    private GrokFaceState lastFaceState;
    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final Runnable faceFallback = this::applyBaseFaceState;
    private ValueCallback<Uri[]> fileCallback;
    private PermissionRequest pendingPermission;
    private String[] pendingPermissionResources;
    /** 悬浮球控制器（配置变化/折叠屏展开时需要重新贴边）。 */
    private IFxScopeControl floatingControl;
    /** 悬浮球所在的 Activity 根容器；折叠/恢复前台时用于重新挂载。 */
    private FrameLayout floatingRoot;
    /** 后端类型探测用短超时 client，避免阻塞页面加载。 */
    private final OkHttpClient probeClient = new OkHttpClient.Builder()
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(5, TimeUnit.SECONDS)
            .build();
    /**
     * dsh 的 launch token 交换用短超时 client。
     *
     * 必须关掉跟随跳转：交换就是一次 303 + Set-Cookie，跟着跳到「./」对我们没有意义，
     * 而且会把那一次响应头丢掉。
     */
    private final OkHttpClient exchangeClient = new OkHttpClient.Builder()
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(5, TimeUnit.SECONDS)
            .followRedirects(false)
            .build();
    /** 扫码同步：扫描桌面端二维码的结果回调。 */
    private final ActivityResultLauncher<ScanOptions> syncScanner =
            registerForActivityResult(new ScanContract(), result -> {
                String contents = result.getContents();
                if (contents != null) handleSyncLink(contents);
            });

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        setupNotifications();
        startKeepAliveService();
        buildUi();
        registerFaceEventListeners();
        getOnBackPressedDispatcher().addCallback(this, new OnBackPressedCallback(true) {
            @Override public void handleOnBackPressed() {
                if (webView != null && webView.canGoBack()) {
                    webView.goBack();
                } else {
                    setEnabled(false);
                    getOnBackPressedDispatcher().onBackPressed();
                }
            }
        });
        activateServerFromIntent(getIntent());
        if (ServerStore.active(this) != null) {
            loadConfiguredUrl(getIntent().getStringExtra(EXTRA_SESSION_ID));
            if (getIntent().getBooleanExtra(EXTRA_SHOW_CONFIG, false)) showServerList();
            if (getIntent().getBooleanExtra(EXTRA_SHOW_SESSIONS, false)) showBusySessions();
        } else showConfig(true, null);
        handleUpdateIntent(getIntent());
        handleSyncIntent(getIntent());
    }

    @Override public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        if (webView != null) webView.invalidate();
        reattachFloatingBall();
    }

    /**
     * 折叠屏展开/旋转导致屏幕宽度变化时，把悬浮球重新贴到新的屏幕边缘。
     * 这里必须读取父容器宽度；manager 自身只有 56dp，不能当作屏幕宽度。
     * onConfigurationChanged 时布局可能尚未完成，所以等 root 的下一次布局。
     */
    private void reattachFloatingBall() {
        final FrameLayout root = floatingRoot;
        final IFxScopeControl ball = floatingControl;
        if (root == null || ball == null) return;
        final float oldX = ball.getX();
        final float oldY = ball.getY();
        final int ballWidth = ball.getView().getWidth();
        final int oldWidth = root.getWidth();
        if (oldWidth <= 0 || ballWidth <= 0) return;
        final boolean leftSide = (oldX + ballWidth / 2f) < oldWidth / 2f;
        final float offset = leftSide ? oldX : (oldWidth - oldX - ballWidth);

        root.post(() -> {
            int newWidth = root.getWidth();
            if (newWidth <= 0 || newWidth == oldWidth) return;
            float newX = leftSide ? offset : newWidth - ballWidth - offset;
            ball.move(newX, oldY, false);
        });
    }

    /**
     * Activity 经历后台/折叠屏配置变化后，FloatingX 的局部容器可能已经脱离 root，
     * 单纯 show() 不会重新 addView。此时重新创建局部悬浮球；正常 attached 时只恢复显示。
     */
    private void restoreFloatingBall() {
        final FrameLayout root = floatingRoot;
        if (root == null) return;
        if (floatingControl == null) {
            installServerHandle(root);
            return;
        }
        FrameLayout manager = floatingControl.getManagerView();
        if (manager == null || manager.getParent() != root) {
            floatingControl.cancel();
            floatingControl = null;
            // 旧 handle 上可能还挂着延迟的睡眠/点击任务，避免重建后误操作旧 View。
            mainHandler.removeCallbacksAndMessages(null);
            installServerHandle(root);
            applyBaseFaceState();
            return;
        }
        floatingControl.show();
        reattachFloatingBall();
    }

    private void startKeepAliveService() {
        Intent service = new Intent(this, KeepAliveService.class);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) startForegroundService(service);
        else startService(service);
    }

    private void styleServerHandle(View button) {
        // 主体：带方向光的深蓝渐变
        GradientDrawable body = new GradientDrawable(GradientDrawable.Orientation.TL_BR,
                new int[]{Color.rgb(96, 188, 255), Color.rgb(34, 130, 244), Color.rgb(12, 56, 160)});
        body.setShape(GradientDrawable.OVAL);
        body.setStroke(dp(1), Color.argb(95, 215, 240, 255));
        // 底部内阴影，增加立体感
        GradientDrawable shade = new GradientDrawable(GradientDrawable.Orientation.TOP_BOTTOM,
                new int[]{Color.argb(0, 3, 16, 60), Color.argb(0, 3, 16, 60), Color.argb(72, 3, 16, 64)});
        shade.setShape(GradientDrawable.OVAL);
        // 顶部玻璃高光
        GradientDrawable gloss = new GradientDrawable(GradientDrawable.Orientation.TOP_BOTTOM,
                new int[]{Color.argb(120, 255, 255, 255), Color.argb(28, 255, 255, 255), Color.argb(0, 255, 255, 255)});
        gloss.setShape(GradientDrawable.OVAL);
        LayerDrawable layers = new LayerDrawable(new Drawable[]{body, shade, gloss});
        layers.setLayerInset(2, dp(7), dp(3), dp(7), dp(19));
        button.setBackground(new RippleDrawable(
                ColorStateList.valueOf(Color.argb(70, 255, 255, 255)), layers, null));
    }

    private void installServerHandle(FrameLayout root) {
        floatingRoot = root;
        FrameLayout handle = new FrameLayout(this);
        handle.setLayoutParams(new FrameLayout.LayoutParams(dp(56), dp(56)));
        handle.setContentDescription("切换服务连接");
        handle.setElevation(dp(8));
        styleServerHandle(handle);
        faceView = new GrokFaceView(this);
        handle.addView(faceView, new FrameLayout.LayoutParams(-1, -1));
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            handle.addOnLayoutChangeListener((view, left, top, right, bottom,
                    oldLeft, oldTop, oldRight, oldBottom) -> view.setSystemGestureExclusionRects(
                    Collections.singletonList(new Rect(0, 0, view.getWidth(), view.getHeight()))));
        }

        final boolean[] awake = new boolean[]{false};
        final boolean[] dragged = new boolean[]{false};
        final float[] touchStart = new float[2];
        final long[] touchStartedAt = new long[1];
        final int touchSlop = ViewConfiguration.get(this).getScaledTouchSlop();
        final Runnable[] sleep = new Runnable[1];
        final Runnable[] handleClick = new Runnable[1];
        // 睡眠态：略缩小、降透明度，半藏于屏幕边缘
        handle.setAlpha(0.72f);
        handle.setScaleX(0.94f);
        handle.setScaleY(0.94f);

        sleep[0] = () -> {
            if (floatingControl == null || !awake[0]) return;
            awake[0] = false;
            applyFaceState(GrokFaceState.SLEEPING);
            handle.animate().cancel();
            handle.animate().alpha(0.72f).scaleX(0.94f).scaleY(0.94f).setDuration(180).start();
            boolean left = floatingControl.getX() + dp(28) < root.getWidth() / 2f;
            floatingControl.move(left ? -dp(28) : root.getWidth() - dp(28), floatingControl.getY(), false);
        };

        handleClick[0] = () -> {
            handle.removeCallbacks(sleep[0]);
            if (!awake[0]) {
                awake[0] = true;
                faceView.wakeTurn();
                faceView.blinkNow();
                applyBaseFaceState();
                handle.animate().cancel();
                handle.animate().alpha(1f).scaleX(1f).scaleY(1f).setDuration(240)
                        .setInterpolator(new OvershootInterpolator(1.6f)).start();
                boolean left = floatingControl.getX() + dp(28) < root.getWidth() / 2f;
                floatingControl.move(left ? dp(8) : root.getWidth() - dp(64), floatingControl.getY(), false);
                handle.postDelayed(sleep[0], 3500);
            } else {
                showServerList();
                handle.postDelayed(sleep[0], 3500);
            }
        };

        FxScopeHelper helper = FxScopeHelper.builder()
                .setLayoutView(handle)
                .setManagerParams(new FrameLayout.LayoutParams(dp(56), dp(56)))
                .setGravity(FxGravity.RIGHT_OR_CENTER)
                .setEnableEdgeAdsorption(true)
                .setEdgeAdsorbDirection(FxAdsorbDirection.LEFT_OR_RIGHT)
                .setEnableScrollOutsideScreen(true)
                .setHalfHidePercent(0.5f)
                .setEnableAnimation(true)
                .setTouchListener(new IFxTouchListener() {
                    @Override public void onDown() { handle.removeCallbacks(sleep[0]); }
                    @Override public void onDragIng(MotionEvent event, float x, float y) { }
                    @Override public boolean onTouch(MotionEvent event, IFxInternalHelper helper) {
                        if (event.getActionMasked() == MotionEvent.ACTION_DOWN) {
                            touchStart[0] = event.getRawX();
                            touchStart[1] = event.getRawY();
                            touchStartedAt[0] = System.currentTimeMillis();
                            dragged[0] = false;
                        } else if (event.getActionMasked() == MotionEvent.ACTION_MOVE) {
                            boolean wasDragged = dragged[0];
                            dragged[0] = Math.hypot(event.getRawX() - touchStart[0],
                                    event.getRawY() - touchStart[1]) >= touchSlop;
                            if (dragged[0]) {
                                if (!wasDragged) {
                                    mainHandler.removeCallbacks(faceFallback);
                                    applyFaceState(GrokFaceState.DRAGGING);
                                    faceView.setGaze(0f, 0f);
                                }
                                faceView.setGaze(clampUnit((event.getRawX() - touchStart[0]) / dp(70)),
                                        clampUnit((event.getRawY() - touchStart[1]) / dp(70)));
                            }
                        } else if (event.getActionMasked() == MotionEvent.ACTION_UP) {
                            long duration = System.currentTimeMillis() - touchStartedAt[0];
                            if (!dragged[0] && duration <= 600) handleClick[0].run();
                            else if (dragged[0]) {
                                awake[0] = false;
                                faceView.setGaze(0f, 0f);
                                applyFaceState(GrokFaceState.SLEEPING);
                                handle.animate().cancel();
                                handle.animate().alpha(0.72f).scaleX(0.94f).scaleY(0.94f)
                                        .setDuration(180).start();
                            }
                        }
                        return false;
                    }
                    @Override public boolean onInterceptTouchEvent(MotionEvent event, IFxInternalHelper helper) { return false; }
                    @Override public void onUp() {
                        if (!dragged[0] && awake[0]) handle.postDelayed(sleep[0], 3500);
                    }
                }).build();
        floatingControl = helper.toControl(root);
        floatingControl.show();
    }

    private float clampUnit(float v) {
        return Math.max(-1f, Math.min(1f, v));
    }

    private void registerFaceEventListeners() {
        SharedPreferences health = getSharedPreferences(KeepAliveService.HEALTH_PREFS, MODE_PRIVATE);
        health.registerOnSharedPreferenceChangeListener(facePrefsListener);
        applyBaseFaceState();
    }

    private final SharedPreferences.OnSharedPreferenceChangeListener facePrefsListener =
            (prefs, key) -> {
                if (key == null || faceView == null) return;
                if (key.equals("active_count")) {
                    applyBaseFaceState();
                } else if (key.equals("last_event")) {
                    long ts = prefs.getLong("last_event_ts", 0L);
                    if (System.currentTimeMillis() - ts > 8000L) return;   // 过期事件忽略
                    String ev = prefs.getString("last_event", "");
                    GrokFaceState s = null;
                    if ("complete".equals(ev)) {
                        s = GrokFaceState.CELEBRATE;
                        faceView.spinOnce();
                    } else if ("approval".equals(ev) || "question".equals(ev)) {
                        s = GrokFaceState.THINKING;
                    } else if ("aborted".equals(ev)) {
                        s = GrokFaceState.SAD;
                    }
                    if (s != null) {
                        applyFaceState(s);
                        mainHandler.removeCallbacks(faceFallback);
                        mainHandler.postDelayed(faceFallback, 3000L);      // 3s 后回落
                    }
                }
            };

    private void applyFaceState(GrokFaceState state) {
        if (faceView == null || state == lastFaceState) return;
        lastFaceState = state;
        faceView.setFaceState(state);
    }

    private void applyBaseFaceState() {
        if (faceView == null) return;
        GrokFaceState s;
        if (webView != null && progress != null && progress.getVisibility() == View.VISIBLE) {
            s = GrokFaceState.LOADING;
        } else {
            SharedPreferences health = getSharedPreferences(KeepAliveService.HEALTH_PREFS, MODE_PRIVATE);
            int active = health.getInt("active_count", 0);
            if (active > 0) {
                s = GrokFaceState.WORKING;
            } else {
                boolean known = false;
                boolean online = false;
                for (ServerStore.Server server : ServerStore.load(this)) {
                    if (!health.contains("checked_" + server.id)) continue;
                    known = true;
                    if (health.getBoolean("online_" + server.id, false)) online = true;
                }
                s = known && !online ? GrokFaceState.DROWSY : GrokFaceState.IDLE;
            }
        }
        applyFaceState(s);
    }

    private void buildUi() {
        FrameLayout root = new FrameLayout(this);
        webView = new WebView(this);
        progress = new ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal);
        progress.setMax(100);
        root.addView(webView, new FrameLayout.LayoutParams(-1, -1));
        root.addView(progress, new FrameLayout.LayoutParams(-1, dp(3), Gravity.TOP));
        setContentView(root);
        installServerHandle(root);

        webView.getSettings().setJavaScriptEnabled(true);
        webView.getSettings().setDomStorageEnabled(true);
        webView.getSettings().setMediaPlaybackRequiresUserGesture(false);
        webView.getSettings().setAllowFileAccess(true);
        webView.getSettings().setBuiltInZoomControls(false);
        webView.addJavascriptInterface(new ThemeBridge(), "AndroidTheme");
        webView.setWebViewClient(new WebViewClient() {
            @Override public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                Uri uri = request.getUrl();
                if (isTrustedServerOrigin(uri)) return false;
                try { startActivity(new Intent(Intent.ACTION_VIEW, uri)); } catch (Exception ignored) {}
                return true;
            }

            /**
             * opencode v2 起服务端要求 HTTP Basic 认证（密码来自 OPENCODE_SERVER_PASSWORD）。
             * WebView 默认不处理 401 challenge，会直接取消请求导致页面空白，
             * 所以这里必须主动交出凭据。
             * 注意：凭据绝不能写进 URL —— 浏览器/WebView 会拒绝构造
             * 「URL 含凭据」的 fetch（同源 API 请求会全部失败）。
             */
            @Override public void onReceivedHttpAuthRequest(WebView view, HttpAuthHandler handler,
                                                               String host, String realm) {
                ServerStore.Server server = ServerStore.active(MainActivity.this);
                if (server != null && isTrustedServerOrigin(Uri.parse(server.baseUrl()))
                        && ServerStore.Server.BACKEND_OPENCODE.equals(server.backend)) {
                    String[] credential = opencodeCredential(server);
                    if (credential != null) {
                        handler.proceed(credential[0], credential[1]);
                        return;
                    }
                }
                // 没有可用凭据时取消，避免弹出系统登录框挡住界面。
                handler.cancel();
            }

            @Override public void onPageStarted(WebView view, String url, Bitmap favicon) {
                super.onPageStarted(view, url, favicon);
                injectUuidPolyfill(view);
            }

            @Override public void onPageFinished(WebView view, String url) {
                super.onPageFinished(view, url);
                installThemeSync();
            }
        });
        webView.setWebChromeClient(new WebChromeClient() {
            @Override public void onProgressChanged(WebView view, int value) {
                progress.setProgress(value);
                boolean loading = value < 100;
                progress.setVisibility(loading ? View.VISIBLE : View.GONE);
                if (loading) applyFaceState(GrokFaceState.LOADING);
                else applyBaseFaceState();
            }
            @Override public boolean onShowFileChooser(WebView view, ValueCallback<Uri[]> callback, FileChooserParams params) {
                if (fileCallback != null) fileCallback.onReceiveValue(null);
                fileCallback = callback;
                try { startActivityForResult(params.createIntent(), FILE_CHOOSER); }
                catch (Exception e) { fileCallback = null; Toast.makeText(MainActivity.this, "无法打开文件选择器", Toast.LENGTH_SHORT).show(); }
                return true;
            }
            @Override public void onPermissionRequest(PermissionRequest request) {
                runOnUiThread(() -> requestWebPermission(request));
            }
        });

    }

    @Override protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        restoreFloatingBall();
        if (activateServerFromIntent(intent)) {
            String sessionId = intent.getStringExtra(EXTRA_SESSION_ID);
            // 页面已在目标服务器/会话上时不再重新加载；跨会话在同服务器内
            // 走前端路由切换（navigateToSession），避免从通知栏打开整页刷新
            if (!isOnTargetPage(sessionId)) {
                navigateToSession(sessionId);
            }
        }
        if (intent.getBooleanExtra(EXTRA_SHOW_CONFIG, false)) showServerList();
        if (intent.getBooleanExtra(EXTRA_SHOW_SESSIONS, false)) {
            intent.removeExtra(EXTRA_SHOW_SESSIONS);
            showBusySessions();
        }
        handleUpdateIntent(intent);
        handleSyncIntent(intent);
    }

    /**
     * opencode 的 HTTP Basic 凭据：token 字段承载 user:pass。
     * opencode 服务端固定用户名为 opencode（忽略 OPENCODE_SERVER_USERNAME），
     * 因此只填密码时补上默认用户名。返回 {user, pass}，无凭据返回 null。
     */
    private static String[] opencodeCredential(ServerStore.Server server) {
        String raw = server.token == null ? "" : server.token.trim();
        if (raw.isEmpty()) return null;
        int colon = raw.indexOf(':');
        if (colon < 0) return new String[]{"opencode", raw};
        String user = raw.substring(0, colon).trim();
        String pass = raw.substring(colon + 1);
        if (user.isEmpty()) user = "opencode";
        return new String[]{user, pass};
    }

    /**
     * opencode v2 前端用于标识服务器的路由 key：base64url(服务器根 URL)。
     * 例：http://127.0.0.1:4096 → aHR0cDovLzEyNy4wLjAuMTo0MDk2
     */
    private static String opencodeServerKey(ServerStore.Server server) {
        String origin = "http://" + server.host + ":" + server.port;
        return base64url(origin);
    }

    private static String base64url(String s) {
        return android.util.Base64.encodeToString(s.getBytes(java.nio.charset.StandardCharsets.UTF_8),
                android.util.Base64.NO_WRAP | android.util.Base64.URL_SAFE | android.util.Base64.NO_PADDING);
    }

    /**
     * 会话的前端路由路径：kimi 为 /sessions/{id}；
     * opencode v2 为 /server/{base64url(origin)}/session/{id}；dsh 无深链。
     */
    private String sessionPath(ServerStore.Server server, String sessionId) {
        if (server == null || sessionId == null || sessionId.isEmpty()) return "/";
        if (ServerStore.Server.BACKEND_KIMI.equals(server.backend)) return "/sessions/" + sessionId;
        if (ServerStore.Server.BACKEND_OPENCODE.equals(server.backend))
            return "/server/" + opencodeServerKey(server) + "/session/" + sessionId;
        return "/";
    }

    /** 当前 WebView 页面是否已指向目标服务器（含目标会话，dsh 无会话深链）。 */
    private boolean isOnTargetPage(String sessionId) {
        if (webView == null) return false;
        String current = webView.getUrl();
        if (current == null) return false;
        ServerStore.Server server = ServerStore.active(this);
        if (server == null) return false;
        String expected = server.baseUrl() + sessionPath(server, sessionId);
        return current.equals(expected) || current.startsWith(expected);
    }

    /** 当前 WebView 是否已停在激活服务器的可路由页面上（可走前端路由切换会话）。 */
    private boolean isOnServerPage() {
        if (webView == null) return false;
        String current = webView.getUrl();
        if (current == null) return false;
        ServerStore.Server server = ServerStore.active(this);
        if (server == null) return false;
        return (ServerStore.Server.BACKEND_KIMI.equals(server.backend)
                    || ServerStore.Server.BACKEND_OPENCODE.equals(server.backend))
                && current.startsWith(server.baseUrl() + "/");
    }

    /**
     * 打开激活服务器上的指定会话。kimi/opencode 前端是 history 路由的 SPA（popstate 驱动），
     * 页面已在同一服务器上时用 pushState + popstate 触发前端路由切换，
     * 避免跨会话点击通知/会话列表时整页重载白屏；其余情况退回整页加载。
     */
    private void navigateToSession(String sessionId) {
        if (sessionId != null && !sessionId.isEmpty() && isOnServerPage()) {
            String safeId = sessionId.replaceAll("[^A-Za-z0-9_-]", "");
            ServerStore.Server server = ServerStore.active(this);
            String path = sessionPath(server, safeId);
            String script = "(function(){try{"
                    + "var p='" + path + "';"
                    + "if(location.pathname!==p){"
                    + "history.pushState(null,'',p);"
                    + "window.dispatchEvent(new PopStateEvent('popstate'));"
                    + "}"
                    + "}catch(e){}})();";
            webView.evaluateJavascript(script, null);
            return;
        }
        loadConfiguredUrl(sessionId);
    }

    private void handleUpdateIntent(Intent intent) {
        String url = intent.getStringExtra(EXTRA_UPDATE_URL);
        String requestedName = intent.getStringExtra(EXTRA_UPDATE_NAME);
        // 无论是否可信都消费掉 extra，避免外部 Intent 在 onNewIntent 中反复触发。
        intent.removeExtra(EXTRA_UPDATE_URL);
        intent.removeExtra(EXTRA_UPDATE_NAME);
        if (!isOfficialUpdateUrl(url)) return;
        Uri updateUri = Uri.parse(url);
        String assetName = updateUri.getLastPathSegment();
        String name = isSafeApkName(requestedName) && requestedName.equals(assetName)
                ? requestedName : assetName;
        DownloadManager.Request request = new DownloadManager.Request(updateUri)
                .setTitle("正在下载 AgentPocket 更新")
                .setDescription(name)
                .setMimeType("application/vnd.android.package-archive")
                .setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
                .setDestinationInExternalFilesDir(this, android.os.Environment.DIRECTORY_DOWNLOADS, name);
        long id = getSystemService(DownloadManager.class).enqueue(request);
        getSharedPreferences(UpdateDownloadReceiver.PREFS, MODE_PRIVATE).edit()
                .putLong("download_id", id).putString("download_name", name).apply();
        Toast.makeText(this, "更新开始下载，完成后将打开安装页面", Toast.LENGTH_LONG).show();
    }

    private static boolean isSafeApkName(String name) {
        return name != null && name.matches("[A-Za-z0-9._-]+\\.apk");
    }

    /** 更新只接受官方仓库的 HTTPS release asset，拒绝任意 APK URL。 */
    private static boolean isOfficialUpdateUrl(String rawUrl) {
        if (rawUrl == null || rawUrl.isEmpty()) return false;
        try {
            Uri uri = Uri.parse(rawUrl);
            String path = uri.getPath();
            return "https".equalsIgnoreCase(uri.getScheme())
                    && "github.com".equalsIgnoreCase(uri.getHost())
                    && uri.getPort() == -1
                    && uri.getQuery() == null && uri.getFragment() == null
                    && path != null && path.startsWith(OFFICIAL_UPDATE_PATH)
                    && isSafeApkName(uri.getLastPathSegment());
        } catch (Exception ignored) {
            return false;
        }
    }


    private void setupNotifications() {
        NotificationManager manager = getSystemService(NotificationManager.class);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            NotificationChannel channel = new NotificationChannel(NOTIFICATION_CHANNEL,
                    "AgentPocket 任务通知", NotificationManager.IMPORTANCE_HIGH);
            channel.setDescription("任务完成、等待回答或审批时通知");
            manager.createNotificationChannel(channel);
        }
        if (Build.VERSION.SDK_INT >= 33 &&
                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, 8);
        }
    }

    /**
     * 为旧版 WebView 注入 crypto.randomUUID polyfill（Chrome/WebView 92 以下不支持）。
     * DeepSeek Harness 前端会调用 crypto.randomUUID 生成 rpcId，缺失时页面报
     * "crypto.randomUUID is not a function"。
     */
    private void injectUuidPolyfill(WebView view) {
        String script = "(function(){" +
                "if(typeof crypto!=='undefined'&&!crypto.randomUUID){" +
                "crypto.randomUUID=function(){" +
                "var u='xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx';" +
                "return u.replace(/[xy]/g,function(c){" +
                "var r=Math.random()*16|0,v=c==='x'?r:(r&0x3|0x8);return v.toString(16);});};}" +
                "})();";
        view.evaluateJavascript(script, null);
    }

    private void installThemeSync() {
        String script = "(function(){" +
                "if(window.__androidThemeSync)return;window.__androidThemeSync=true;" +
                "function sync(){" +
                "var e=document.body||document.documentElement,c=getComputedStyle(e).backgroundColor;" +
                "if(!c||c==='rgba(0, 0, 0, 0)'||c==='transparent')c=getComputedStyle(document.documentElement).backgroundColor;" +
                "var m=c&&c.match(/[\\d.]+/g),dark=matchMedia('(prefers-color-scheme: dark)').matches;" +
                "if(m&&m.length>=3){var r=+m[0],g=+m[1],b=+m[2];dark=(r*299+g*587+b*114)<128000;c='rgb('+r+','+g+','+b+')';}" +
                "AndroidTheme.update(c||'',dark);}" +
                "new MutationObserver(sync).observe(document.documentElement,{attributes:true,subtree:true,attributeFilter:['class','style','data-theme']});" +
                "matchMedia('(prefers-color-scheme: dark)').addEventListener('change',sync);sync();" +
                "})();";
        webView.evaluateJavascript(script, null);
    }

    private class ThemeBridge {
        @SuppressWarnings("deprecation")
        @JavascriptInterface public void update(String color, boolean dark) {
            runOnUiThread(() -> {
                int background = dark ? Color.rgb(18, 18, 18) : Color.WHITE;
                try {
                    if (color != null && color.startsWith("rgb(")) {
                        String[] values = color.substring(4, color.length() - 1).split(",");
                        background = Color.rgb(Integer.parseInt(values[0].trim()),
                                Integer.parseInt(values[1].trim()), Integer.parseInt(values[2].trim()));
                    }
                } catch (Exception ignored) {}
                // 状态栏和导航栏背景色跟随网页主题
                getWindow().setStatusBarColor(background);
                getWindow().setNavigationBarColor(background);
                // 图标颜色：暗底用白色图标，亮底用黑色图标
                View decor = getWindow().getDecorView();
                WindowInsetsControllerCompat controller = new WindowInsetsControllerCompat(getWindow(), decor);
                controller.setAppearanceLightStatusBars(!dark);
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    controller.setAppearanceLightNavigationBars(!dark);
                }
            });
        }
    }

    private void requestWebPermission(PermissionRequest request) {
        if (!isTrustedServerOrigin(request.getOrigin())) {
            request.deny();
            return;
        }
        List<String> resources = new ArrayList<>();
        List<String> runtimePermissions = new ArrayList<>();
        for (String resource : request.getResources()) {
            if (PermissionRequest.RESOURCE_VIDEO_CAPTURE.equals(resource)) {
                resources.add(resource);
                if (Build.VERSION.SDK_INT >= 23 &&
                        checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
                    runtimePermissions.add(Manifest.permission.CAMERA);
                }
            } else if (PermissionRequest.RESOURCE_AUDIO_CAPTURE.equals(resource)) {
                resources.add(resource);
                if (Build.VERSION.SDK_INT >= 23 &&
                        checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                    runtimePermissions.add(Manifest.permission.RECORD_AUDIO);
                }
            } else {
                request.deny();
                return;
            }
        }
        if (resources.isEmpty()) {
            request.deny();
            return;
        }
        pendingPermission = request;
        pendingPermissionResources = resources.toArray(new String[0]);
        if (!runtimePermissions.isEmpty()) {
            requestPermissions(runtimePermissions.toArray(new String[0]), 7);
        } else {
            request.grant(pendingPermissionResources);
            pendingPermission = null;
            pendingPermissionResources = null;
        }
    }

    @Override public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(code, permissions, results);
        if (code == 7 && pendingPermission != null) {
            boolean granted = true;
            for (int result : results) granted &= result == PackageManager.PERMISSION_GRANTED;
            if (granted) pendingPermission.grant(pendingPermissionResources);
            else pendingPermission.deny();
            pendingPermission = null;
            pendingPermissionResources = null;
        }
    }

    /** WebView 只在当前配置服务的 origin 内加载；其它页面交给系统浏览器。 */
    private boolean isTrustedServerOrigin(Uri uri) {
        if (uri == null || uri.getScheme() == null || uri.getHost() == null) return false;
        if (!"http".equalsIgnoreCase(uri.getScheme()) && !"https".equalsIgnoreCase(uri.getScheme())) return false;
        ServerStore.Server server = ServerStore.active(this);
        if (server == null) return false;
        Uri expected = Uri.parse(server.baseUrl());
        int expectedPort = expected.getPort();
        int actualPort = uri.getPort();
        if (actualPort < 0) actualPort = "https".equalsIgnoreCase(uri.getScheme()) ? 443 : 80;
        if (expectedPort < 0) expectedPort = "https".equalsIgnoreCase(expected.getScheme()) ? 443 : 80;
        return expected.getScheme().equalsIgnoreCase(uri.getScheme())
                && expected.getHost().equalsIgnoreCase(uri.getHost())
                && expectedPort == actualPort;
    }

    private void showServerList() {
        showServerList(false);
    }

    private void showServerList(boolean openSessions) {
        List<ServerStore.Server> servers = ServerStore.load(this);
        String active = ServerStore.activeId(this);
        SharedPreferences health = getSharedPreferences(KeepAliveService.HEALTH_PREFS, MODE_PRIVATE);
        LinearLayout list = new LinearLayout(this);
        list.setOrientation(LinearLayout.VERTICAL);
        list.setPadding(dp(20), dp(4), dp(20), dp(8));
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("服务连接")
                .setView(list).setNegativeButton("关闭", null).create();

        LinearLayout tabBar = new LinearLayout(this);
        tabBar.setOrientation(LinearLayout.HORIZONTAL);
        Button tabServers = new Button(this);
        tabServers.setText("服务连接");
        Button tabSessions = new Button(this);
        tabSessions.setText("活跃会话");
        for (Button tab : new Button[]{ tabServers, tabSessions }) {
            tab.setTextSize(14);
            tab.setAllCaps(false);
            tab.setElevation(0);
            tab.setStateListAnimator(null);
        }
        tabBar.addView(tabServers, new LinearLayout.LayoutParams(0, dp(46), 1));
        LinearLayout.LayoutParams tabSessionsParams = new LinearLayout.LayoutParams(0, dp(46), 1);
        tabSessionsParams.setMargins(dp(8), 0, 0, 0);
        tabBar.addView(tabSessions, tabSessionsParams);
        LinearLayout.LayoutParams tabBarParams = new LinearLayout.LayoutParams(-1, dp(46));
        tabBarParams.setMargins(0, 0, 0, dp(10));
        list.addView(tabBar, tabBarParams);

        LinearLayout serverPage = new LinearLayout(this);
        serverPage.setOrientation(LinearLayout.VERTICAL);

        RecyclerView recyclerView = new RecyclerView(this);
        recyclerView.setHasFixedSize(true);
        recyclerView.setLayoutManager(new LinearLayoutManager(this));
        List<ServerStore.Server> mutableServers = new ArrayList<>(servers);
        ServerListAdapter adapter = new ServerListAdapter(dialog, mutableServers, active, health);
        recyclerView.setAdapter(adapter);
        serverPage.addView(recyclerView, new LinearLayout.LayoutParams(-1, -2));

        ItemTouchHelper.Callback callback = new ItemTouchHelper.SimpleCallback(
                ItemTouchHelper.UP | ItemTouchHelper.DOWN, 0) {
            @Override
            public boolean onMove(RecyclerView recyclerView,
                                  RecyclerView.ViewHolder viewHolder,
                                  RecyclerView.ViewHolder target) {
                int from = viewHolder.getBindingAdapterPosition();
                int to = target.getBindingAdapterPosition();
                if (from == RecyclerView.NO_POSITION || to == RecyclerView.NO_POSITION) return false;
                adapter.moveItem(from, to);
                ServerStore.save(MainActivity.this, adapter.getServers(), active);
                return true;
            }

            @Override
            public void onSwiped(RecyclerView.ViewHolder viewHolder, int direction) {}
        };
        new ItemTouchHelper(callback).attachToRecyclerView(recyclerView);

        LinearLayout actions = new LinearLayout(this);
        actions.setOrientation(LinearLayout.HORIZONTAL);

        Button refresh = new Button(this);
        refresh.setText("刷新页面");
        UiKit.styleSecondaryButton(this, refresh);

        Button copy = new Button(this);
        copy.setText("复制配置");
        UiKit.styleSecondaryButton(this, copy);

        Button sync = new Button(this);
        sync.setText("同步连接");
        UiKit.styleSecondaryButton(this, sync);

        LinearLayout.LayoutParams refreshParams = new LinearLayout.LayoutParams(0, dp(50), 1);
        refreshParams.setMargins(0, 0, dp(5), 0);
        actions.addView(refresh, refreshParams);
        LinearLayout.LayoutParams copyParams = new LinearLayout.LayoutParams(0, dp(50), 1);
        copyParams.setMargins(dp(5), 0, dp(5), 0);
        actions.addView(copy, copyParams);
        LinearLayout.LayoutParams syncParams = new LinearLayout.LayoutParams(0, dp(50), 1);
        syncParams.setMargins(dp(5), 0, 0, 0);
        actions.addView(sync, syncParams);
        serverPage.addView(actions, new LinearLayout.LayoutParams(-1, dp(50)));

        Button add = new Button(this);
        add.setText("＋  添加服务连接");
        UiKit.styleOutlinePrimaryButton(this, add);
        LinearLayout.LayoutParams addParams = new LinearLayout.LayoutParams(-1, dp(50));
        addParams.setMargins(0, dp(8), 0, 0);
        serverPage.addView(add, addParams);

        refresh.setOnClickListener(v -> {
            dialog.dismiss();
            if (webView != null) webView.reload();
        });
        copy.setOnClickListener(v -> { dialog.dismiss(); copyServerConfig(); });
        sync.setOnClickListener(v -> { dialog.dismiss(); launchSyncScanner(); });
        add.setOnClickListener(v -> { dialog.dismiss(); showConfig(false, null, true); });

        LinearLayout sessionsPage = buildSessionsPage(dialog);

        list.addView(serverPage, new LinearLayout.LayoutParams(-1, -2));
        list.addView(sessionsPage, new LinearLayout.LayoutParams(-1, -2));

        Runnable selectServers = () -> {
            styleTab(tabServers, true);
            styleTab(tabSessions, false);
            serverPage.setVisibility(View.VISIBLE);
            sessionsPage.setVisibility(View.GONE);
        };
        Runnable selectSessions = () -> {
            styleTab(tabServers, false);
            styleTab(tabSessions, true);
            serverPage.setVisibility(View.GONE);
            sessionsPage.setVisibility(View.VISIBLE);
        };
        tabServers.setOnClickListener(v -> selectServers.run());
        tabSessions.setOnClickListener(v -> selectSessions.run());
        if (openSessions) selectSessions.run(); else selectServers.run();

        showModernDialog(dialog, null);
    }

    private void styleTab(Button tab, boolean selected) {
        tab.setTextColor(selected ? UiKit.BLUE : UiKit.BUTTON_TEXT);
        tab.setBackground(UiKit.rippledPanel(this,
                selected ? UiKit.BLUE_BG : UiKit.BUTTON_BG,
                selected ? UiKit.BLUE_STROKE : UiKit.BUTTON_STROKE,
                1, 14, UiKit.BLUE_RIPPLE));
    }

    /** 活跃会话页：与服务器卡片同款样式，点击跳转到对应会话，长按置顶。 */
    private LinearLayout buildSessionsPage(AlertDialog dialog) {
        LinearLayout page = new LinearLayout(this);
        page.setOrientation(LinearLayout.VERTICAL);
        fillSessionsPage(page, dialog);
        return page;
    }

    /** 渲染活跃会话列表；置顶状态变化后整体重填。 */
    private void fillSessionsPage(LinearLayout page, AlertDialog dialog) {
        page.removeAllViews();
        JSONArray sessions;
        try {
            sessions = new JSONArray(getSharedPreferences(KeepAliveService.HEALTH_PREFS, MODE_PRIVATE)
                    .getString("busy_sessions", "[]"));
        } catch (Exception e) {
            sessions = new JSONArray();
        }
        List<ServerStore.Server> servers = ServerStore.load(this);
        // 置顶以本地持久化为准（busy_sessions 快照可能还没来得及打标）
        JSONArray pinned = KeepAliveService.loadPinned(this);
        Set<String> pinnedKeys = new HashSet<>();
        for (int i = 0; i < pinned.length(); i++) {
            JSONObject p = pinned.optJSONObject(i);
            if (p != null) pinnedKeys.add(p.optString("serverId") + "|" + p.optString("sessionId"));
        }

        List<JSONObject> entries = new ArrayList<>();
        for (int i = 0; i < sessions.length(); i++) {
            JSONObject o = sessions.optJSONObject(i);
            if (o != null) entries.add(o);
        }

        if (entries.isEmpty()) {
            TextView empty = new TextView(this);
            empty.setText("暂无运行中的会话");
            empty.setTextSize(14);
            empty.setTextColor(UiKit.TEXT_SECONDARY);
            empty.setGravity(Gravity.CENTER);
            empty.setPadding(0, dp(24), 0, dp(24));
            page.addView(empty, new LinearLayout.LayoutParams(-1, -2));
            return;
        }

        // 排序：置顶运行中 → 置顶已完成 → 其余（稳定排序保持原顺序）
        Collections.sort(entries, (a, b) ->
                sessionRank(a, pinnedKeys) - sessionRank(b, pinnedKeys));

        ScrollView scroll = new ScrollView(this);
        LinearLayout cards = new LinearLayout(this);
        cards.setOrientation(LinearLayout.VERTICAL);
        for (JSONObject o : entries) {
            String serverId = o.optString("serverId");
            String sessionId = o.optString("sessionId");
            String title = o.optString("title", "");
            String serverName = o.optString("serverName", "");
            boolean isPinned = pinnedKeys.contains(serverId + "|" + sessionId);
            boolean done = o.optBoolean("done");
            String state = o.optString("state", "working");
            String activity = done ? "已完成，等你介入" : o.optString("activity", "");
            ServerStore.Server server = null;
            for (ServerStore.Server s : servers) {
                if (s.id.equals(serverId)) { server = s; break; }
            }

            LinearLayout card = new LinearLayout(this);
            card.setOrientation(LinearLayout.HORIZONTAL);
            card.setGravity(Gravity.CENTER_VERTICAL);
            card.setPadding(dp(9), dp(8), dp(14), dp(8));
            card.setBackground(UiKit.cardBackground(this, isPinned));

            ImageView icon = backendIconView(server != null ? server.backend : ServerStore.Server.BACKEND_KIMI);
            LinearLayout.LayoutParams logoParams = new LinearLayout.LayoutParams(dp(26), dp(26));
            logoParams.setMargins(0, 0, dp(8), 0);
            card.addView(icon, logoParams);

            LinearLayout text = new LinearLayout(this);
            text.setOrientation(LinearLayout.VERTICAL);
            if (isMeaningfulSessionTitle(title)) {
                TextView titleView = new TextView(this);
                titleView.setText(title);
                titleView.setTextSize(16);
                titleView.setTextColor(UiKit.TEXT_PRIMARY);
                titleView.setSingleLine(true);
                titleView.setEllipsize(TextUtils.TruncateAt.END);
                text.addView(titleView);
            }
            TextView sub = new TextView(this);
            String address = server != null ? server.host + ":" + server.port : "";
            String subText = !serverName.isEmpty()
                    ? (address.isEmpty() ? serverName : serverName + " · " + address)
                    : address;
            sub.setText(subText);
            sub.setTextSize(13);
            sub.setTextColor(UiKit.TEXT_SECONDARY);
            if (text.getChildCount() > 0) sub.setPadding(0, dp(3), 0, 0);
            text.addView(sub);
            if (!activity.isEmpty()) {
                TextView act = new TextView(this);
                act.setText(activity);
                act.setTextSize(12);
                act.setTextColor(done ? UiKit.BLUE : UiKit.TEXT_SECONDARY);
                act.setSingleLine(true);
                act.setEllipsize(TextUtils.TruncateAt.END);
                act.setPadding(0, dp(3), 0, 0);
                text.addView(act);
            }
            card.addView(text, new LinearLayout.LayoutParams(0, -2, 1));

            LinearLayout.LayoutParams tailParams = new LinearLayout.LayoutParams(dp(20), dp(20));
            tailParams.setMargins(dp(8), 0, 0, 0);
            if (done) {
                TextView mark = new TextView(this);
                mark.setText("✓");
                mark.setTextSize(15);
                mark.setTextColor(UiKit.BLUE);
                mark.setGravity(Gravity.CENTER);
                card.addView(mark, tailParams);
            } else if ("working".equals(state)) {
                ProgressBar spinner = new ProgressBar(this);
                spinner.setIndeterminate(true);
                spinner.setIndeterminateTintList(ColorStateList.valueOf(UiKit.BLUE));
                card.addView(spinner, tailParams);
            } else {
                // background / approval / question：主 agent 没在干活，不转圈
                TextView mark = new TextView(this);
                mark.setText("background".equals(state) ? "⏳" : "!");
                mark.setTextSize(14);
                mark.setTextColor(UiKit.TEXT_SECONDARY);
                mark.setGravity(Gravity.CENTER);
                card.addView(mark, tailParams);
            }

            final String targetServerId = serverId;
            final String targetSessionId = sessionId;
            card.setOnClickListener(v -> { dialog.dismiss(); openSession(targetServerId, targetSessionId); });
            card.setOnLongClickListener(v -> { togglePinned(o, page, dialog); return true; });

            card.setMinimumHeight(dp(52));
            LinearLayout.LayoutParams cardParams = new LinearLayout.LayoutParams(-1, -2);
            cardParams.setMargins(0, 0, 0, dp(6));
            cards.addView(card, cardParams);
        }
        scroll.addView(cards, new ViewGroup.LayoutParams(-1, -2));
        page.addView(scroll, new LinearLayout.LayoutParams(-1, -2));

        if (pinnedKeys.isEmpty()) {
            TextView hint = new TextView(this);
            hint.setText("长按会话可置顶，完成后会通知你介入");
            hint.setTextSize(12);
            hint.setTextColor(UiKit.TEXT_SECONDARY);
            hint.setGravity(Gravity.CENTER);
            hint.setPadding(0, dp(4), 0, 0);
            page.addView(hint, new LinearLayout.LayoutParams(-1, -2));
        }
    }

    /** 置顶运行中 0 → 置顶已完成 1 → 其余 2。 */
    private int sessionRank(JSONObject o, Set<String> pinnedKeys) {
        boolean pinned = pinnedKeys.contains(o.optString("serverId") + "|" + o.optString("sessionId"));
        if (!pinned) return 2;
        return o.optBoolean("done") ? 1 : 0;
    }

    /** 长按置顶/取消置顶：置顶的会话完成后仍留在列表并推送通知。 */
    private void togglePinned(JSONObject entry, LinearLayout page, AlertDialog dialog) {
        String serverId = entry.optString("serverId");
        String sessionId = entry.optString("sessionId");
        JSONArray pinned = KeepAliveService.loadPinned(this);
        int removeAt = -1;
        for (int i = 0; i < pinned.length(); i++) {
            JSONObject p = pinned.optJSONObject(i);
            if (p != null && serverId.equals(p.optString("serverId"))
                    && sessionId.equals(p.optString("sessionId"))) {
                removeAt = i;
                break;
            }
        }
        if (removeAt >= 0) {
            pinned.remove(removeAt);
            KeepAliveService.savePinned(this, pinned);
            Toast.makeText(this, "已取消置顶", Toast.LENGTH_SHORT).show();
        } else {
            try {
                pinned.put(new JSONObject()
                        .put("serverId", serverId)
                        .put("serverName", entry.optString("serverName"))
                        .put("sessionId", sessionId)
                        .put("title", entry.optString("title")));
            } catch (Exception ignored) {}
            KeepAliveService.savePinned(this, pinned);
            Toast.makeText(this, "已置顶，完成后会通知你", Toast.LENGTH_SHORT).show();
        }
        fillSessionsPage(page, dialog);
    }

    private class ServerListAdapter extends RecyclerView.Adapter<ServerListAdapter.ViewHolder> {
        private final AlertDialog dialog;
        private final List<ServerStore.Server> servers;
        private final String activeId;
        private final SharedPreferences health;

        ServerListAdapter(AlertDialog dialog, List<ServerStore.Server> servers,
                          String activeId, SharedPreferences health) {
            this.dialog = dialog;
            this.servers = servers;
            this.activeId = activeId;
            this.health = health;
        }

        @Override public int getItemCount() { return servers.size(); }

        List<ServerStore.Server> getServers() { return servers; }

        void moveItem(int from, int to) {
            if (from == to) return;
            ServerStore.Server item = servers.remove(from);
            servers.add(to, item);
            notifyItemMoved(from, to);
        }

        @Override public ViewHolder onCreateViewHolder(ViewGroup parent, int viewType) {
            Context context = parent.getContext();
            LinearLayout card = new LinearLayout(context);
            card.setGravity(Gravity.CENTER_VERTICAL);
            card.setPadding(dp(9), dp(9), dp(14), dp(9));
            RecyclerView.LayoutParams cardParams = new RecyclerView.LayoutParams(-1, dp(66));
            cardParams.setMargins(0, 0, 0, dp(6));
            card.setLayoutParams(cardParams);

            ImageView backendIcon = backendIconView(ServerStore.Server.BACKEND_KIMI);
            LinearLayout.LayoutParams logoParams = new LinearLayout.LayoutParams(dp(26), dp(26));
            logoParams.setMargins(0, 0, dp(8), 0);
            card.addView(backendIcon, logoParams);

            LinearLayout text = new LinearLayout(context);
            text.setOrientation(LinearLayout.VERTICAL);
            TextView title = new TextView(context);
            title.setTextSize(16);
            title.setTextColor(UiKit.TEXT_PRIMARY);
            TextView address = new TextView(context);
            address.setTextSize(13);
            address.setTextColor(UiKit.TEXT_SECONDARY);
            address.setPadding(0, dp(3), 0, 0);
            text.addView(title);
            text.addView(address);
            card.addView(text, new LinearLayout.LayoutParams(0, -2, 1));

            TextView badge = serverBadge("当前", UiKit.BLUE, UiKit.BLUE_BADGE_BG);
            badge.setVisibility(View.GONE);
            LinearLayout.LayoutParams badgeParams = new LinearLayout.LayoutParams(dp(44), dp(28));
            card.addView(badge, badgeParams);

            ImageButton edit = serverIcon(R.drawable.ic_edit, "", false);
            ImageButton delete = serverIcon(R.drawable.ic_delete, "", true);
            LinearLayout.LayoutParams iconParams = new LinearLayout.LayoutParams(dp(38), dp(42));
            iconParams.setMargins(dp(3), 0, 0, 0);
            card.addView(edit, iconParams);
            card.addView(delete, iconParams);

            return new ViewHolder(card, backendIcon, title, address, badge, edit, delete);
        }

        @Override public void onBindViewHolder(ViewHolder holder, int position) {
            ServerStore.Server server = servers.get(position);
            boolean selected = server.id.equals(activeId);

            holder.card.setBackground(UiKit.cardBackground(MainActivity.this, selected));

            holder.backendIcon.setImageResource(ServerStore.Server.BACKEND_DSH.equals(server.backend)
                    ? R.drawable.ic_backend_dsh
                    : ServerStore.Server.BACKEND_OPENCODE.equals(server.backend)
                            ? R.drawable.ic_backend_opencode
                            : R.drawable.ic_backend_kimi);
            holder.backendIcon.clearColorFilter();
            boolean known = health.contains("checked_" + server.id);
            boolean online = health.getBoolean("online_" + server.id, false);
            if (!known || !online) {
                holder.backendIcon.setColorFilter(UiKit.ICON_DISABLED);
            }

            holder.title.setText(server.name);
            holder.address.setText(server.host + ":" + server.port);
            holder.badge.setVisibility(selected ? View.VISIBLE : View.GONE);

            holder.edit.setContentDescription("编辑 " + server.name);
            holder.delete.setContentDescription("删除 " + server.name);

            holder.card.setOnClickListener(v -> { dialog.dismiss(); switchServer(server.id); });
            holder.edit.setOnClickListener(v -> { dialog.dismiss(); showConfig(false, server, true); });
            holder.delete.setOnClickListener(v -> { dialog.dismiss(); deleteServer(server); });
        }

        class ViewHolder extends RecyclerView.ViewHolder {
            final LinearLayout card;
            final ImageView backendIcon;
            final TextView title, address, badge;
            final ImageButton edit, delete;

            ViewHolder(LinearLayout card, ImageView backendIcon, TextView title, TextView address,
                       TextView badge, ImageButton edit, ImageButton delete) {
                super(card);
                this.card = card;
                this.backendIcon = backendIcon;
                this.title = title;
                this.address = address;
                this.badge = badge;
                this.edit = edit;
                this.delete = delete;
            }
        }
    }

    /** 把全部服务器配置序列化为统一交换格式并复制到系统剪贴板（与桌面端格式一致，可互相导入）。 */
    private void copyServerConfig() {
        List<ServerStore.Server> servers = ServerStore.load(this);
        JSONArray items = new JSONArray();
        for (ServerStore.Server server : servers) try {
            items.put(server.json());
        } catch (Exception ignored) {}
        JSONObject doc = new JSONObject();
        try {
            doc.put("schema", 1)
                    .put("activeId", ServerStore.activeId(this))
                    .put("servers", items);
        } catch (Exception ignored) {}
        ClipboardManager clipboard = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
        clipboard.setPrimaryClip(ClipData.newPlainText("服务连接配置", doc.toString()));
        Toast.makeText(this, "配置已复制到剪贴板（含 API 凭据，注意安全）", Toast.LENGTH_LONG).show();
    }

    // ---------- 扫码同步（手机端 ⇄ 桌面端） ----------

    /** 处理 agentpocket://sync 深链（系统相机扫码拉起）。 */
    private void handleSyncIntent(Intent intent) {
        Uri data = intent.getData();
        if (data == null) return;
        intent.setData(null);
        handleSyncLink(data.toString());
    }

    /** 解析二维码/深链文本，合法则弹出同步方向选择。 */
    private void handleSyncLink(String text) {
        SyncClient.SyncLink link = SyncClient.parseLink(text);
        if (link == null) {
            Toast.makeText(this, "不是有效的服务连接同步二维码", Toast.LENGTH_SHORT).show();
            return;
        }
        showSyncChoice(link);
    }

    private void launchSyncScanner() {
        ScanOptions options = new ScanOptions();
        options.setDesiredBarcodeFormats(ScanOptions.QR_CODE);
        options.setPrompt("对准电脑上的手机配对二维码");
        options.setBeepEnabled(false);
        options.setOrientationLocked(false);
        syncScanner.launch(options);
    }

    private void showSyncChoice(SyncClient.SyncLink link) {
        AlertDialog dialog = new AlertDialog.Builder(this)
                .setTitle("扫码成功")
                .setMessage("已连接电脑 " + link.host + ":" + link.port + "，请选择配置传输方向。")
                .setPositiveButton("获取电脑配置", (d, w) -> fetchDesktopConfig(link))
                .setNeutralButton("取消", null)
                .setNegativeButton("上传手机配置", (d, w) -> uploadPhoneConfig(link))
                .create();
        showModernDialog(dialog, null);
    }

    private void fetchDesktopConfig(SyncClient.SyncLink link) {
        SyncClient.fetch(probeClient, this, link, new SyncClient.FetchCallback() {
            @Override public void onMerged(int count) {
                showSyncResult("同步成功", "已从电脑获取 " + count + " 个服务连接。");
                restartListener();
                applyBaseFaceState();
                if (webView != null && webView.getUrl() == null) loadConfiguredUrl();
            }
            @Override public void onError(String message) {
                Toast.makeText(MainActivity.this, message, Toast.LENGTH_LONG).show();
            }
        });
    }

    private void uploadPhoneConfig(SyncClient.SyncLink link) {
        int count = ServerStore.load(this).size();
        SyncClient.upload(probeClient, this, link, new SyncClient.UploadCallback() {
            @Override public void onSent() {
                showSyncResult("发送成功", "已发送 " + count + " 个服务连接，请在电脑上确认导入。");
            }
            @Override public void onError(String message) {
                Toast.makeText(MainActivity.this, message, Toast.LENGTH_LONG).show();
            }
        });
    }

    /** 同步成功提示框。 */
    private void showSyncResult(String title, String message) {
        AlertDialog dialog = new AlertDialog.Builder(this)
                .setTitle(title)
                .setMessage(message)
                .setPositiveButton("好", null)
                .create();
        showModernDialog(dialog, null);
    }

    String selectedBackend(RadioButton[] radios) {
        String backend = ServerStore.Server.BACKEND_KIMI;
        for (RadioButton r : radios) {
            if (r.isChecked()) {
                Object tag = r.getTag();
                if (tag != null) backend = tag.toString();
                break;
            }
        }
        return backend;
    }

    /** 服务器后端类型图标：dsh 用鲸鱼 logo，Kimi 用官方 logo，opencode 用终端形 logo。 */
    private ImageView backendIconView(String backend) {
        ImageView icon = new ImageView(this);
        icon.setImageResource(ServerStore.Server.BACKEND_DSH.equals(backend) ? R.drawable.ic_backend_dsh
                : ServerStore.Server.BACKEND_OPENCODE.equals(backend) ? R.drawable.ic_backend_opencode
                : R.drawable.ic_backend_kimi);
        icon.setScaleType(android.widget.ImageView.ScaleType.CENTER_INSIDE);
        return icon;
    }

    private TextView serverBadge(String text, int textColor, int backgroundColor) {
        TextView badge = new TextView(this);
        badge.setText(text);
        badge.setTextSize(12);
        badge.setTextColor(textColor);
        badge.setGravity(Gravity.CENTER);
        GradientDrawable background = new GradientDrawable();
        background.setColor(backgroundColor);
        background.setCornerRadius(dp(10));
        badge.setBackground(background);
        return badge;
    }

    private ImageButton serverIcon(int icon, String description, boolean destructive) {
        ImageButton button = new ImageButton(this);
        button.setImageResource(icon);
        button.setScaleType(android.widget.ImageView.ScaleType.CENTER);
        button.setPadding(dp(9), dp(9), dp(9), dp(9));
        button.setContentDescription(description);
        button.setBackground(UiKit.rippledPanel(this,
                destructive ? UiKit.DANGER_BG : UiKit.ICON_BG,
                destructive ? UiKit.DANGER_STROKE : UiKit.ICON_STROKE,
                1, 11, destructive ? UiKit.DANGER_RIPPLE : UiKit.ICON_RIPPLE));
        return button;
    }

    private void switchServer(String id) {
        List<ServerStore.Server> servers = ServerStore.load(this);
        ServerStore.save(this, servers, id);
        loadConfiguredUrl();
    }

    /** 活跃会话入口：直接打开服务器列表的"活跃会话"页签。 */
    private void showBusySessions() {
        showServerList(true);
    }

    /** 过滤掉默认的占位会话标题，避免在卡片里展示无意义的文字。 */
    private boolean isMeaningfulSessionTitle(String title) {
        if (title == null) return false;
        String trimmed = title.trim();
        if (trimmed.isEmpty()) return false;
        return !"会话".equals(trimmed)
                && !"点击查看会话".equals(trimmed)
                && !"点击查看 Kimi 会话".equals(trimmed)
                && !"OpenCode 会话".equals(trimmed)
                && !"New Session".equals(trimmed);
    }

    private void openSession(String serverId, String sessionId) {
        List<ServerStore.Server> servers = ServerStore.load(this);
        for (ServerStore.Server server : servers) {
            if (server.id.equals(serverId)) {
                ServerStore.save(this, servers, serverId);
                navigateToSession(sessionId);
                return;
            }
        }
    }

    private void deleteServer(ServerStore.Server target) {
        List<ServerStore.Server> servers = new ArrayList<>(ServerStore.load(this));
        if (servers.size() <= 1) { Toast.makeText(this, "至少保留一个服务连接", Toast.LENGTH_SHORT).show(); return; }
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("删除 " + target.name + "？")
                .setMessage(target.host + ":" + target.port)
                .setNegativeButton("取消", null).setPositiveButton("删除", (d, w) -> {
                    boolean wasActive = target.id.equals(ServerStore.activeId(this));
                    servers.removeIf(s -> s.id.equals(target.id));
                    String active = ServerStore.activeId(this);
                    if (wasActive) active = servers.get(0).id;
                    ServerStore.save(this, servers, active);
                    restartListener();
                    if (wasActive) loadConfiguredUrl();
                }).create();
        showModernDialog(dialog, null);
    }

    private boolean activateServerFromIntent(Intent intent) {
        String requested = intent.getStringExtra(EXTRA_SERVER_ID);
        if (requested == null || requested.isEmpty()) return false;
        List<ServerStore.Server> servers = ServerStore.load(this);
        for (ServerStore.Server server : servers) {
            if (server.id.equals(requested)) {
                ServerStore.save(this, servers, requested);
                intent.removeExtra(EXTRA_SERVER_ID);
                return true;
            }
        }
        return false;
    }

    private void showConfig(boolean required, ServerStore.Server editing) {
        showConfig(required, editing, false);
    }

    private void showConfig(boolean required, ServerStore.Server editing, boolean returnToList) {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(dp(24), dp(8), dp(24), dp(8));
        TextView hint = new TextView(this);
        hint.setText("可直接粘贴 Kimi 输出的完整连接地址或整段启动信息，下面内容会自动识别。");
        hint.setTextSize(14);
        hint.setTextColor(UiKit.TEXT_HINT);
        hint.setLineSpacing(dp(3), 1f);
        hint.setPadding(0, 0, 0, dp(18));
        TextView quickLabel = fieldLabel("快速导入");
        EditText pasted = modernField("粘贴完整地址或启动信息", true);
        pasted.setSingleLine(false);
        pasted.setMinLines(2);
        Button recognize = new Button(this);
        recognize.setText("识别并填充");
        UiKit.styleFilledPrimaryButton(this, recognize);
        LinearLayout.LayoutParams recognizeParams = new LinearLayout.LayoutParams(-1, dp(46));
        recognizeParams.setMargins(0, 0, 0, dp(2));
        recognize.setLayoutParams(recognizeParams);
        TextView detailLabel = fieldLabel("连接详情");
        detailLabel.setPadding(0, dp(18), 0, dp(7));
        TextView backendLabel = fieldLabel("Agent 类型");
        final RadioButton kimiRadio = new RadioButton(this);
        kimiRadio.setText("Kimi Code");
        kimiRadio.setTextSize(14);
        kimiRadio.setTag(ServerStore.Server.BACKEND_KIMI);
        final RadioButton dshRadio = new RadioButton(this);
        dshRadio.setText("DeepSeek Harness");
        dshRadio.setTextSize(14);
        dshRadio.setTag(ServerStore.Server.BACKEND_DSH);
        final RadioButton ocRadio = new RadioButton(this);
        ocRadio.setText("OpenCode");
        ocRadio.setTextSize(14);
        ocRadio.setTag(ServerStore.Server.BACKEND_OPENCODE);
        final RadioButton[] backendRadios = { kimiRadio, dshRadio, ocRadio };
        RadioGroup backendGroup = new RadioGroup(this);
        backendGroup.setOrientation(RadioGroup.HORIZONTAL);
        backendGroup.setPadding(0, 0, 0, dp(10));
        backendGroup.addView(kimiRadio);
        backendGroup.addView(dshRadio);
        backendGroup.addView(ocRadio);
        String editingBackend = editing == null ? ServerStore.Server.BACKEND_KIMI : editing.backend;
        kimiRadio.setChecked(ServerStore.Server.BACKEND_KIMI.equals(editingBackend));
        dshRadio.setChecked(ServerStore.Server.BACKEND_DSH.equals(editingBackend));
        ocRadio.setChecked(ServerStore.Server.BACKEND_OPENCODE.equals(editingBackend));
        EditText name = modernField("服务连接名称（例如：工作站）", false);
        name.setText(editing == null ? "" : editing.name);
        EditText ip = modernField("主机 IP 或域名", false);
        ip.setText(editing == null ? "" : editing.host);
        EditText port = modernField("端口", false);
        port.setInputType(android.text.InputType.TYPE_CLASS_NUMBER);
        port.setText(String.valueOf(editing == null ? 58627 : editing.port));
        EditText token = modernField("Token（Kimi 令牌；dsh 密钥；OpenCode 登录密码）", false);
        token.setInputType(android.text.InputType.TYPE_CLASS_TEXT |
                android.text.InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD);
        token.setText(editing == null ? "" : editing.token);
        // 用**回调传进来的那个按钮**，不要在这里回头扫 RadioGroup。
        // RadioGroup 的互斥是异步的：CompoundButton.setChecked 先通知应用层的监听器、
        // 再由 RadioGroup 的 tracker 取消旧选中，所以此刻新旧两个按钮都还是选中的；
        // 按数组顺序扫会命中前面那个旧按钮——症状就是 hint 慢一拍（选了 dsh 还显示 Kimi）。
        android.widget.CompoundButton.OnCheckedChangeListener tokenHint =
                (button, checked) -> {
                    if (!checked) return;
                    token.setHint(tokenHintFor(String.valueOf(button.getTag())));
                };
        kimiRadio.setOnCheckedChangeListener(tokenHint);
        dshRadio.setOnCheckedChangeListener(tokenHint);
        ocRadio.setOnCheckedChangeListener(tokenHint);
        // 编辑态：setChecked 发生在监听器绑定前，需手动让 hint 贴合当前选中后端。
        token.setHint(tokenHintFor(selectedBackend(backendRadios)));
        recognize.setOnClickListener(v -> {
            ParsedConnection parsed = parseConnection(pasted.getText().toString());
            if (parsed == null) {
                Toast.makeText(this, "没有识别到有效的连接地址", Toast.LENGTH_SHORT).show();
                return;
            }
            applyParsed(parsed, ip, port, token);
            if (name.getText().toString().trim().isEmpty()) name.setText(parsed.host + ":" + parsed.port);
            // 回环地址在手机上指手机自身，连不上；dsh 绑回环时启动行里只有它，
            // 用户很容易就这么存进去，然后在"打开页面 401 / 显示不在线"之间打转。
            if (isLoopbackHost(parsed.host)) {
                Toast.makeText(this,
                        "识别到的是 127.0.0.1（本机回环），手机访问不到。请把主机改成服务器的 Tailscale 地址。",
                        Toast.LENGTH_LONG).show();
            } else {
                Toast.makeText(this, "已识别，正在探测 Agent 类型…", Toast.LENGTH_SHORT).show();
            }
            probeBackend(parsed.host, parsed.port, token.getText().toString().trim(), backend -> runOnUiThread(() -> {
                String chosen = backend != null ? backend : parsed.backend;
                for (RadioButton r : backendRadios) {
                    r.setChecked(chosen.equals(r.getTag()));
                }
                if (backend == null) {
                    Toast.makeText(this, "未能确认 Agent 类型，已按 "
                            + (ServerStore.Server.BACKEND_OPENCODE.equals(chosen) ? "OpenCode"
                                    : ServerStore.Server.BACKEND_DSH.equals(chosen) ? "DeepSeek Harness" : "Kimi Code")
                            + " 处理", Toast.LENGTH_SHORT).show();
                } else {
                    Toast.makeText(this,
                            ServerStore.Server.BACKEND_OPENCODE.equals(chosen) ? "已探测到 OpenCode"
                            : ServerStore.Server.BACKEND_DSH.equals(chosen) ? "已探测到 DeepSeek Harness"
                            : "已探测到 Kimi Code",
                            Toast.LENGTH_SHORT).show();
                }
            }));
        });
        box.addView(hint); box.addView(quickLabel); box.addView(pasted); box.addView(recognize); box.addView(detailLabel);
        box.addView(backendLabel); box.addView(backendGroup);
        box.addView(name); box.addView(ip); box.addView(port); box.addView(token);
        ScrollView scroll = new ScrollView(this);
        scroll.setFillViewport(true);
        scroll.addView(box);

        AlertDialog dialog = new AlertDialog.Builder(this)
            .setTitle(editing == null ? "添加服务连接" : "编辑服务连接")
            .setView(scroll)
            .setCancelable(!required)
            .setNegativeButton(required ? null : "取消", null)
            .setPositiveButton("保存并连接", null)
            .create();
        if (returnToList) {
            dialog.setOnCancelListener(ignored -> showServerList());
            dialog.setOnDismissListener(ignored -> {
                // 按钮“取消”触发 dismiss 而不是 cancel，单独在显示后绑定。
            });
        }
        Runnable bindSave = () -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(v -> {
            if (!pasted.getText().toString().trim().isEmpty()) {
                ParsedConnection parsed = parseConnection(pasted.getText().toString());
                if (parsed == null) {
                    Toast.makeText(this, "没有识别到有效的连接地址", Toast.LENGTH_SHORT).show(); return;
                }
                applyParsed(parsed, ip, port, token);
            }
            String host = ip.getText().toString().trim();
            String displayName = name.getText().toString().trim();
            int p;
            try { p = Integer.parseInt(port.getText().toString()); } catch (Exception e) { p = -1; }
            if (host.isEmpty() || host.matches(".*[\\s/:?#].*") || p < 1 || p > 65535) {
                Toast.makeText(this, "请检查 IP 和端口", Toast.LENGTH_SHORT).show(); return;
            }
            // 回环地址在手机上指手机自身。放它过去的话，添加时一切正常，
            // 之后却永远连不上（不在线 + 打开 401），很难往"地址填错了"想。
            if (isLoopbackHost(host)) {
                Toast.makeText(this,
                        "127.0.0.1 / localhost 是手机自己，连不到服务器。请填服务器的 Tailscale 地址（如 100.x.y.z）。",
                        Toast.LENGTH_LONG).show();
                return;
            }
            if (displayName.isEmpty()) displayName = host + ":" + p;
            List<ServerStore.Server> servers = new ArrayList<>(ServerStore.load(this));
            String id = editing == null ? ServerStore.newId() : editing.id;
            String backend = selectedBackend(backendRadios);
            // token 栏对三种后端都保留：kimi 是访问令牌，dsh 是会话 cookie（粘启动行
            // 会自动换好），opencode 是登录凭据。dsh 早先不需要 token，0.2 起页面与
            // /api 都要它；在这里清掉的话，添加时看着没问题，一打开就 401。
            String rawToken = token.getText().toString().trim();
            // 快照进 lambda：下面要跨一次异步交换再保存，期间这些值都不该变。
            final String finalDisplayName = displayName;
            final String finalHost = host;
            final int finalPort = p;
            resolveTokenThen(backend, finalHost, finalPort, rawToken, resolved -> {
                ServerStore.Server saved = new ServerStore.Server(id, finalDisplayName, finalHost, finalPort, resolved, backend);
                if (editing == null) servers.add(saved);
                else for (int i = 0; i < servers.size(); i++) if (servers.get(i).id.equals(id)) servers.set(i, saved);
                ServerStore.save(this, servers, id);
                dialog.dismiss();
                restartListener();
                loadConfiguredUrl();
            });
        });
        Runnable bindActions = () -> {
            bindSave.run();
            if (returnToList) {
                Button cancel = dialog.getButton(AlertDialog.BUTTON_NEGATIVE);
                if (cancel != null) cancel.setOnClickListener(v -> {
                    dialog.setOnDismissListener(null);
                    dialog.dismiss();
                    showServerList();
                });
            }
        };
        showModernDialog(dialog, bindActions);
    }

    private TextView fieldLabel(String text) {
        TextView label = new TextView(this);
        label.setText(text);
        label.setTextSize(13);
        label.setTextColor(UiKit.TEXT_LABEL);
        label.setPadding(0, 0, 0, dp(7));
        return label;
    }

    private EditText modernField(String hint, boolean multiline) {
        EditText field = new EditText(this);
        field.setHint(hint);
        field.setTextSize(15);
        field.setTextColor(UiKit.TEXT_PRIMARY);
        field.setHintTextColor(UiKit.FIELD_HINT);
        field.setPadding(dp(14), dp(11), dp(14), dp(11));
        field.setSingleLine(!multiline);
        GradientDrawable background = new GradientDrawable();
        background.setColor(UiKit.CARD_BG);
        background.setCornerRadius(dp(12));
        background.setStroke(dp(1), UiKit.FIELD_STROKE);
        field.setBackground(background);
        LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(-1, multiline ? dp(82) : dp(50));
        params.setMargins(0, 0, 0, dp(10));
        field.setLayoutParams(params);
        return field;
    }

    private void showModernDialog(AlertDialog dialog, Runnable afterShow) {
        dialog.setOnShowListener(ignored -> {
            GradientDrawable panel = new GradientDrawable();
            panel.setColor(Color.WHITE);
            panel.setCornerRadius(dp(22));
            dialog.getWindow().setBackgroundDrawable(panel);
            Button positive = dialog.getButton(AlertDialog.BUTTON_POSITIVE);
            if (positive != null) positive.setTextColor(UiKit.BLUE);
            Button negative = dialog.getButton(AlertDialog.BUTTON_NEGATIVE);
            if (negative != null) negative.setTextColor(UiKit.DIALOG_NEGATIVE);
            if (afterShow != null) afterShow.run();
        });
        dialog.show();
    }

    private void restartListener() {
        stopService(new Intent(this, KeepAliveService.class));
        startKeepAliveService();
    }

    private static class ParsedConnection {
        final String host, token, backend;
        final int port;
        ParsedConnection(String host, int port, String token) {
            this(host, port, token, ServerStore.Server.BACKEND_KIMI);
        }
        ParsedConnection(String host, int port, String token, String backend) {
            this.host = host; this.port = port; this.token = token; this.backend = backend;
        }
    }

    private ParsedConnection parseConnection(String text) {
        try {
            boolean isDsh = text.contains("dsh web") || text.contains("DeepSeek Harness");
            boolean isOc = text.contains("opencode serve") || text.contains("OpenCode") || text.contains("opencode");
            String raw = null;
            if (isDsh) {
                // dsh 启动输出形如 "dsh web: http://127.0.0.1:3080/?token=… (LAN: http://100.x.y.z:3080/?token=…)",
                // 优先取 LAN 地址。注意 dsh 只在绑 0.0.0.0 时才打印 LAN 段；
                // 若它绑在回环上（常见做法：回环 + socat 转发到 tailnet），就只有 127.0.0.1，
                // 那个地址在手机上指手机自身，必须让用户改填服务器的 Tailscale 地址。
                Matcher lanMatch = Pattern.compile("LAN: (https?://[^\\s)]+)").matcher(text);
                if (lanMatch.find()) raw = lanMatch.group(1);
            }
            if (raw == null) {
                Matcher urlMatch = Pattern.compile("https?://[^\\s]+", Pattern.CASE_INSENSITIVE).matcher(text);
                raw = urlMatch.find() ? urlMatch.group() : text.trim();
            }
            raw = raw.replaceAll("[),;，。]+$", "");
            Uri uri = Uri.parse(raw);
            String host = uri.getHost();
            int port = uri.getPort();
            if (host == null || host.isEmpty()) return null;
            if (port < 1) port = "https".equalsIgnoreCase(uri.getScheme()) ? 443 : 80;
            String foundToken = "";
            if (isOc) {
                // opencode v2：凭据来自 OPENCODE_SERVER_PASSWORD（或 user:pass），
                // 直接从粘贴文本提取，避免用户手抄。
                Matcher pw = Pattern.compile(
                        "(?i)OPENCODE_SERVER_PASSWORD\\s*=\\s*(\\S+)").matcher(text);
                if (pw.find()) {
                    foundToken = "opencode:" + pw.group(1);
                } else {
                    Matcher up = Pattern.compile(
                            "(?i)(?:user(?:name)?|OPENCODE_SERVER_USERNAME)\\s*[:=]\\s*"
                                    + "([^\\s:]+)\\s*[:=]\\s*(\\S+)").matcher(text);
                    if (up.find()) foundToken = up.group(1) + ":" + up.group(2);
                }
            }
            if (!isDsh && !isOc) {
                String fragment = uri.getFragment();
                if (fragment != null) foundToken = Uri.parse("http://local/?" + fragment).getQueryParameter("token");
                if (foundToken == null || foundToken.isEmpty()) foundToken = uri.getQueryParameter("token");
                if (foundToken == null || foundToken.isEmpty()) {
                    Matcher tokenMatch = Pattern.compile("(?i)(?:auth[-_ ]?token|token)\\s*[:=]\\s*([A-Za-z0-9._~-]+)").matcher(text);
                    foundToken = tokenMatch.find() ? tokenMatch.group(1) : "";
                }
            }
            return new ParsedConnection(host, port, foundToken == null ? "" : foundToken,
                    isDsh ? ServerStore.Server.BACKEND_DSH
                            : isOc ? ServerStore.Server.BACKEND_OPENCODE
                                    : ServerStore.Server.BACKEND_KIMI);
        } catch (Exception ignored) { return null; }
    }

    /**
     * 保存前把 dsh 那一栏的输入换成可长期使用的 cookie，其余后端原样返回。
     *
     * 用户在 dsh 栏可能填了：启动行（含 `?token=`）、已经拿到的 `name=value` cookie、
     * 或空着。前两种都归一到 cookie 再落盘；换不到就原样保存（不静默清空），让监控
     * 与页面如实报 401，而不是把用户刚填的内容悄悄丢掉。
     */
    private void resolveTokenThen(String backend, String host, int port, String raw,
                                  java.util.function.Consumer<String> then) {
        if (!ServerStore.Server.BACKEND_DSH.equals(backend) || raw.isEmpty()) {
            then.accept(raw);
            return;
        }
        // 已经是 cookie：直接用，不发请求。
        String existing = DshAuth.parseCookie(raw);
        if (existing != null) {
            then.accept(existing);
            return;
        }
        String launch = DshAuth.launchToken(raw);
        if (launch == null) {
            then.accept(raw);
            return;
        }
        String base = "http://" + host + ":" + port;
        Request request = new Request.Builder()
                .url(DshAuth.exchangeUrl(base, launch))
                .build();
        exchangeClient.newCall(request).enqueue(new Callback() {
            @Override public void onFailure(Call call, IOException e) {
                runOnUiThread(() -> then.accept(raw));
            }
            @Override public void onResponse(Call call, Response response) {
                String cookie = null;
                try (Response r = response) {
                    cookie = DshAuth.cookieFromSetCookie(r.headers("Set-Cookie"));
                } catch (Exception ignored) {}
                String resolved = cookie != null ? cookie : raw;
                runOnUiThread(() -> then.accept(resolved));
            }
        });
    }

    /**
     * 把识别结果填进表单——「识别并填充」与「保存并连接」两条路径共用这一处。
     *
     * token 只在解析结果非空时覆盖：三种后端的启动输出里都不含各自的凭据
     * （dsh 只有每次启动都变的 launch token，密钥在数据目录里），解析结果必然是
     * 空串。无条件覆盖会把用户刚填好的凭据清掉，症状就是"填了密钥还是 401"。
     */
    private void applyParsed(ParsedConnection parsed, EditText ip, EditText port, EditText token) {
        ip.setText(parsed.host);
        port.setText(String.valueOf(parsed.port));
        if (!parsed.token.isEmpty()) token.setText(parsed.token);
    }

    /** 回环地址：在手机上指手机自身，永远连不到服务器。 */
    private static boolean isLoopbackHost(String host) {
        if (host == null) return false;
        String h = host.trim().toLowerCase();
        return h.equals("localhost") || h.equals("127.0.0.1") || h.startsWith("127.")
                || h.equals("::1") || h.equals("[::1]");
    }

    /** 后端类型探测回调：backend 为 null 表示无法确认。 */
    private interface BackendProbe { void onResult(String backend); }

    /**
     * 自动探测服务器后端类型。
     * dsh 特征：GET /manifest.webmanifest 返回 dsh 自己的 JSON 清单
     * （name=DeepSeek Harness / short_name=DSH）；kimi 上是 404，opencode 上是 HTML。
     * dsh 0.2 起 /api 要求浏览器会话 cookie，而探测发生在服务还没保存、也就还取不到
     * cookie 的时候，所以这里必须用免鉴权的路径。
     * opencode 特征：GET /api/config 返回 JSON（v2 为配置文件数组），需要 HTTP Basic 认证；
     * Kimi 特征：GET /api/v1/healthz 返回 {"ok":true}。它是 Kimi 明文保留的免鉴权
     * 存活端点，开启了访问令牌也能探测到。
     *
     * @param opencodeToken 编辑框里的 token（user:pass），供 opencode 探测携带认证
     */
    private void probeBackend(String host, int port, String opencodeToken, BackendProbe callback) {
        String base = "http://" + host + ":" + port;
        Request dshProbe = new Request.Builder()
                .url(base + "/manifest.webmanifest")
                .build();
        probeClient.newCall(dshProbe).enqueue(new Callback() {
            @Override public void onFailure(Call call, IOException e) { probeOpencode(); }
            @Override public void onResponse(Call call, Response response) {
                try (Response r = response) {
                    String body = r.body() != null ? r.body().string() : "";
                    if (r.isSuccessful() && isDshManifest(body)) {
                        callback.onResult(ServerStore.Server.BACKEND_DSH);
                        return;
                    }
                } catch (Exception ignored) {}
                probeOpencode();
            }
            private void probeOpencode() {
                Request.Builder builder = new Request.Builder()
                        .url(base + "/api/config")
                        .header("Accept", "application/json");
                String raw = opencodeToken == null ? "" : opencodeToken.trim();
                if (!raw.isEmpty()) {
                    int colon = raw.indexOf(':');
                    String user = colon < 0 ? "opencode" : raw.substring(0, colon).trim();
                    String pass = colon < 0 ? raw : raw.substring(colon + 1);
                    if (user.isEmpty()) user = "opencode";
                    builder.header("Authorization", basicHeader(user + ":" + pass));
                }
                probeClient.newCall(builder.build()).enqueue(new Callback() {
                    @Override public void onFailure(Call call, IOException e) { probeKimi(); }
                    @Override public void onResponse(Call call, Response response) {
                        try (Response r = response) {
                            String body = r.body() != null ? r.body().string() : "";
                            String trimmed = body.trim();
                            // v2 返回配置文件数组，v1 返回单个配置对象。
                            if (r.isSuccessful()
                                    && (trimmed.startsWith("[") || trimmed.startsWith("{"))) {
                                callback.onResult(ServerStore.Server.BACKEND_OPENCODE);
                                return;
                            }
                        } catch (Exception ignored) {}
                        probeKimi();
                    }
                });
            }
            private void probeKimi() {
                Request kimiProbe = new Request.Builder().url(base + "/api/v1/healthz").build();
                probeClient.newCall(kimiProbe).enqueue(new Callback() {
                    @Override public void onFailure(Call call, IOException e) { callback.onResult(null); }
                    @Override public void onResponse(Call call, Response response) {
                        try (Response r = response) {
                            String body = r.body() != null ? r.body().string() : "";
                            callback.onResult(r.isSuccessful() && body.contains("\"ok\":true")
                                    ? ServerStore.Server.BACKEND_KIMI : null);
                        } catch (Exception ignored) { callback.onResult(null); }
                    }
                });
            }
        });
    }

    /** Token 字段的提示文案：dsh 粘启动行即可（会自动换成会话 cookie）。 */
    private static String tokenHintFor(String backend) {
        if (ServerStore.Server.BACKEND_OPENCODE.equals(backend)) {
            return "OpenCode 登录密码或 用户名:密码（如 opencode:opencode）";
        }
        if (ServerStore.Server.BACKEND_DSH.equals(backend)) {
            return "dsh 的启动行（dsh web: http://…?token=…），会自动换成会话 cookie";
        }
        return "Token（Kimi 专用）";
    }

    /** `/manifest.webmanifest` 是否是 dsh 的清单。kimi 上是 404、opencode 上是 HTML。 */
    private static boolean isDshManifest(String body) {
        try {
            JSONObject value = new JSONObject(body);
            return "DeepSeek Harness".equals(value.optString("name", ""))
                    || "DSH".equals(value.optString("short_name", ""));
        } catch (Exception ignored) {
            return false;
        }
    }

    private void loadConfiguredUrl() {
        loadConfiguredUrl(null);
    }

    private static String escapeHtml(String s) {
        return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
                .replace("\"", "&quot;").replace("'", "&#39;");
    }

    /** 构造 HTTP Basic 头值。 */
    static String basicHeader(String userPass) {
        return "Basic " + android.util.Base64.encodeToString(
                userPass.getBytes(java.nio.charset.StandardCharsets.UTF_8),
                android.util.Base64.NO_WRAP);
    }

    private void loadConfiguredUrl(String sessionId) {
        ServerStore.Server server = ServerStore.active(this);
        if (server == null) return;
        if (ServerStore.Server.BACKEND_DSH.equals(server.backend)) {
            // dsh 0.2 起页面与 /api 都要求浏览器会话 cookie。cookie 得先种进
            // WebView 的 CookieManager 再导航——它绑定 host:port，且由服务端验签，
            // 手工塞请求头没用（loadUrl 的 header 也只作用于这一次文档请求，
            // 页面内的 /api 请求一样拿不到）。dsh 前端也没有 URL 会话深链。
            loadDshWithCookie(server);
            return;
        }
        if (ServerStore.Server.BACKEND_OPENCODE.equals(server.backend)) {
            // 认证交给 WebViewClient.onReceivedHttpAuthRequest（HTTP Basic）。
            // 这里绝不能把凭据塞进 URL 或 loadUrl 的 header：
            // 凭据进 URL 会让页面内所有同源 fetch 构造失败（WebView/浏览器都会拒绝），
            // 而 loadUrl 的 header 只作用于这一次文档请求，后续 API 请求拿不到。
            if (sessionId != null && !sessionId.isEmpty()) {
                webView.loadUrl(server.baseUrl() + sessionPath(server, sessionId));
            } else {
                // v2 前端会直接从 /api/project 与 /api/session 加载项目与会话。
                webView.loadUrl(server.baseUrl() + "/");
            }
            return;
        }
        String url = server.baseUrl() + "/";
        if (sessionId != null && !sessionId.isEmpty()) {
            url += "sessions/" + sessionId;
        }
        String token = server.token;
        if (token != null && !token.isEmpty()) {
            url += "#token=" + Uri.encode(token);
        }
        webView.loadUrl(url);
    }

    /**
     * 给 WebView 种上 dsh 的会话 cookie 再打开首页。
     *
     * cookie 是保存连接时用 launch token 换好、存在配置里的（见 resolveTokenThen），
     * 这里直接种下去。但 **`setCookie` 本身是异步的**——同步接着 loadUrl 会赶在
     * cookie 落进 CookieManager 之前发出请求，首帧就是 401；dsh 不会自己跳回来，
     * 页面就停在那行提示上。所以要等回调。
     *
     * 取不到 cookie 就照常打开：页面会显示 dsh 自己的 401 提示，比卡在空白页好排查
     * （也就是说 cookie 过期/没换到的症状是看到那行提示，而不是加不上这个服务）。
     */
    private void loadDshWithCookie(ServerStore.Server server) {
        String home = server.baseUrl() + "/";
        String cookie = DshAuth.cookie(server);
        if (cookie == null) {
            Log.w("MainActivity", "配置里没有可用的 dsh cookie，直接打开首页");
            webView.loadUrl(home);
            return;
        }
        CookieManager manager = CookieManager.getInstance();
        manager.setAcceptCookie(true);
        manager.setCookie(home,
                DshAuth.cookieNameOf(cookie) + "=" + DshAuth.cookieValueOf(cookie) + "; path=/",
                accepted -> {
                    if (accepted == null || !accepted) {
                        Log.w("MainActivity", "WebView 拒绝了 dsh cookie，直接打开首页");
                    }
                    mainHandler.post(() -> webView.loadUrl(home));
                });
    }

    @Override protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == FILE_CHOOSER && fileCallback != null) {
            fileCallback.onReceiveValue(WebChromeClient.FileChooserParams.parseResult(resultCode, data));
            fileCallback = null;
        }
    }

    @Override protected void onDestroy() {
        getSharedPreferences(KeepAliveService.HEALTH_PREFS, MODE_PRIVATE)
                .unregisterOnSharedPreferenceChangeListener(facePrefsListener);
        mainHandler.removeCallbacksAndMessages(null);
        if (floatingControl != null) {
            floatingControl.cancel();
            floatingControl = null;
        }
        floatingRoot = null;
        if (webView != null) { webView.stopLoading(); webView.destroy(); }
        super.onDestroy();
    }

    @Override protected void onStart() {
        super.onStart();
        isVisible = true;
        restoreFloatingBall();
    }

    @Override protected void onStop() {
        isVisible = false;
        super.onStop();
    }

    private int dp(int value) { return UiKit.dp(this, value); }
}
