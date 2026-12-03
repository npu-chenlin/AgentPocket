package com.local.kimiapp;

import android.util.Log;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.IOException;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicLong;

import okhttp3.Call;
import okhttp3.Callback;
import okhttp3.HttpUrl;
import okhttp3.OkHttpClient;
import okhttp3.Request;
import okhttp3.Response;
import okhttp3.WebSocket;
import okhttp3.WebSocketListener;

/**
 * Kimi Code web 服务器监听器 —— Kimi 2.8+ 协议。
 *
 * 数据来源分三层：
 *
 * 1. 基线：GET /api/v1/sessions?archived=false&page_size=100。会话是扁平结构，
 *    activity 为 idle | turn | background，pending_interaction 为
 *    none | approval | question，last_turn_outcome 为 completed | interrupted | failed。
 * 2. 全局事件：WebSocket /api/v1/ws 的 session 帧（created / updated / archived /
 *    restored / deleted）带完整会话状态。忙碌、待交互与回合结果都以它为准，所以
 *    通知不依赖订阅。
 * 3. 订阅：只对忙碌会话发 subscribe，接收 item 帧生成活动行、task 帧统计后台任务。
 *    订阅会补发整页 turns，空闲会话订阅得不偿失，转为空闲时立即退订。
 *
 * 心跳：服务端每 10 秒发 ping，20 秒收不到消息就断开，必须回 pong。
 */
public class KimiServerMonitor extends ServerMonitor {
    private static final String TAG = "KimiWsMonitor";
    private static final long ACTIVITY_NOTIFY_MS = 1000;
    private static final String DEFAULT_TITLE = "点击查看会话";

    private static final class Session {
        String title = DEFAULT_TITLE;
        String activity = "idle";
        String pending = "none";
        String lastOutcome = "";
        String activityText = "";
        final Set<String> runningTasks = new HashSet<>();
        boolean subscribed;
    }

    private final Map<String, Session> sessions = new HashMap<>();
    /** 每次建立连接递增；旧 WebSocket 的回调不得影响当前连接。 */
    private final AtomicLong socketGeneration = new AtomicLong();
    private long lastActivityNotify;

    public KimiServerMonitor(MonitorHost host, ServerStore.Server server, OkHttpClient client) {
        super(host, server, client);
    }

    // ------------------------------------------------------------------
    // ServerMonitor
    // ------------------------------------------------------------------

    @Override public void start() {
        if (stopped) return;
        connected = false;
        notifySummary();
        fetchSessions(this::connectWebSocket);
    }

    @Override public List<String> busySessionTitles() {
        List<String> titles = new ArrayList<>();
        synchronized (sessions) {
            for (Session s : sessions.values()) {
                if (!"idle".equals(s.activity)) titles.add(s.title);
            }
        }
        return titles;
    }

    @Override public List<String[]> busySessions() {
        List<String[]> result = new ArrayList<>();
        synchronized (sessions) {
            for (Map.Entry<String, Session> entry : sessions.entrySet()) {
                Session s = entry.getValue();
                if ("idle".equals(s.activity)) continue;
                String state;
                String activity;
                if ("approval".equals(s.pending)) {
                    state = "approval";
                    activity = "等待审批";
                } else if ("question".equals(s.pending)) {
                    state = "question";
                    activity = "等待回答";
                } else if ("background".equals(s.activity)) {
                    state = "background";
                    activity = s.runningTasks.isEmpty()
                            ? "主 agent 已完成"
                            : "主 agent 已完成 · 等 " + s.runningTasks.size() + " 个后台任务";
                } else {
                    state = "working";
                    activity = s.activityText;
                }
                result.add(new String[]{ server.id, entry.getKey(), s.title, activity, state });
            }
        }
        return result;
    }

    @Override protected String getTitle(String sessionId) {
        synchronized (sessions) {
            Session s = sessions.get(sessionId);
            return s != null ? s.title : DEFAULT_TITLE;
        }
    }

    // ------------------------------------------------------------------
    // 基线
    // ------------------------------------------------------------------

    private void fetchSessions(Runnable then) {
        HttpUrl url;
        try {
            url = HttpUrl.get(server.baseUrl() + "/api/v1/sessions").newBuilder()
                    .addQueryParameter("archived", "false")
                    .addQueryParameter("page_size", "100")
                    .build();
        } catch (Exception e) { scheduleReconnect(); return; }

        client.newCall(authorize(url)).enqueue(new Callback() {
            @Override public void onFailure(Call call, IOException e) {
                Log.w(TAG, server.name + " 拉会话列表失败: " + e.getMessage());
                scheduleReconnect();
            }
            @Override public void onResponse(Call call, Response response) {
                try (Response ignored = response) {
                    if (!response.isSuccessful()) throw new IOException("HTTP " + response.code());
                    JSONArray items = new JSONObject(response.body().string())
                            .getJSONObject("data").getJSONArray("items");
                    synchronized (sessions) {
                        sessions.clear();
                        for (int i = 0; i < items.length(); i++) {
                            JSONObject item = items.getJSONObject(i);
                            String id = item.optString("id", "");
                            if (id.isEmpty()) continue;
                            Session s = new Session();
                            s.title = titleOf(item.optString("title", ""));
                            s.activity = item.optString("activity", "idle");
                            s.pending = item.optString("pending_interaction", "none");
                            s.lastOutcome = item.optString("last_turn_outcome", "");
                            sessions.put(id, s);
                        }
                        activeCount = countBusy();
                    }
                    notifySummary();
                    then.run();
                } catch (Exception e) {
                    Log.w(TAG, server.name + " 会话列表解析失败", e);
                    scheduleReconnect();
                }
            }
        });
    }

    // ------------------------------------------------------------------
    // WebSocket
    // ------------------------------------------------------------------

    private void connectWebSocket() {
        if (stopped) return;
        final long generation = socketGeneration.incrementAndGet();
        if (webSocket != null) webSocket.cancel();
        String wsUrl = server.baseUrl().replace("http://", "ws://").replace("https://", "wss://")
                + "/api/v1/ws";
        Request.Builder req = new Request.Builder().url(wsUrl);
        if (server.token != null && !server.token.isEmpty()) {
            req.header("Sec-WebSocket-Protocol", "kimi-code.bearer." + server.token);
        }

        webSocket = client.newWebSocket(req.build(), new WebSocketListener() {
            @Override public void onOpen(WebSocket ws, Response response) {
                if (!isCurrentSocket(ws, generation)) return;
                Log.i(TAG, server.name + " WS open");
                connected = true;
                reconnectDelay = RECONNECT_BASE_MS;
                setHealth(true);
                notifySummary();
                resubscribeBusy(ws, generation);
            }

            @Override public void onMessage(WebSocket ws, String text) {
                if (isCurrentSocket(ws, generation)) handleMessage(ws, generation, text);
            }

            @Override public void onClosing(WebSocket ws, int code, String reason) {
                if (!isCurrentSocket(ws, generation)) return;
                ws.close(code, reason);
            }

            @Override public void onClosed(WebSocket ws, int code, String reason) {
                if (!isCurrentSocket(ws, generation)) return;
                connected = false;
                setHealth(false);
                notifySummary();
                scheduleReconnect();
            }

            @Override public void onFailure(WebSocket ws, Throwable t, Response response) {
                if (!isCurrentSocket(ws, generation)) return;
                Log.w(TAG, server.name + " WS failure: " + t.getMessage());
                connected = false;
                setHealth(false);
                notifySummary();
                scheduleReconnect();
            }
        });
    }

    private boolean isCurrentSocket(WebSocket ws, long generation) {
        return !stopped && generation == socketGeneration.get() && webSocket == ws;
    }

    private void handleMessage(WebSocket ws, long generation, String text) {
        try {
            JSONObject msg = new JSONObject(text);
            switch (msg.optString("type", "")) {
                case "ping":
                    sendJson(ws, new JSONObject().put("type", "pong"));
                    break;
                case "response":
                    if (msg.optInt("code", 0) != 0) {
                        Log.w(TAG, server.name + " 命令失败: " + text);
                    }
                    break;
                case "session":
                    handleSessionEvent(ws, generation, msg);
                    break;
                case "turns":
                    seedActivity(msg);
                    break;
                case "item.started":
                case "item.ended":
                    handleItem(msg);
                    break;
                case "task.list":
                case "task":
                    handleTasks(msg);
                    break;
                default:
                    break;
            }
        } catch (JSONException e) {
            Log.w(TAG, server.name + " 坏帧: " + text.substring(0, Math.min(200, text.length())));
        }
    }

    // ------------------------------------------------------------------
    // 事件
    // ------------------------------------------------------------------

    /** 全局会话事件：唯一的忙碌/待交互/回合结果来源。 */
    private void handleSessionEvent(WebSocket ws, long generation, JSONObject msg) {
        JSONObject obj = msg.optJSONObject("session");
        if (obj == null) return;
        String id = obj.optString("id", "");
        if (id.isEmpty()) return;

        String change = msg.optString("change", "");
        if ("deleted".equals(change) || "archived".equals(change)) {
            synchronized (sessions) { sessions.remove(id); }
            activeCount = countBusy();
            notifySummary();
            return;
        }

        String activity = obj.optString("activity", "idle");
        String pending = obj.optString("pending_interaction", "none");
        String outcome = obj.optString("last_turn_outcome", "");
        String title = titleOf(obj.optString("title", ""));
        String key = eventKey(obj, msg);

        Session prev;
        Session cur;
        synchronized (sessions) {
            prev = sessions.get(id);
            cur = prev != null ? prev : new Session();
            sessions.put(id, cur);
            cur.title = title;
            cur.activity = activity;
            cur.pending = pending;
            cur.lastOutcome = outcome;
            if ("idle".equals(activity)) {
                cur.activityText = "";
                cur.runningTasks.clear();
            }
        }

        // 基线里的会话不通知：只有观察到跃迁才提醒，避免重连时把旧状态重放一遍。
        if (prev != null) {
            if (!pending.equals(prev.pending)) {
                if ("approval".equals(pending)) {
                    publishEvent("approval");
                    if (!MainActivity.isVisible) {
                        maybeNotify(id, "approval:" + key, "Kimi Code · 等待审批", title);
                    }
                } else if ("question".equals(pending)) {
                    publishEvent("question");
                    if (!MainActivity.isVisible) {
                        maybeNotify(id, "question:" + key, "Kimi Code · 待回答", title);
                    }
                }
            }
            if ("turn".equals(prev.activity) && !"turn".equals(activity)) {
                boolean failed = "failed".equals(outcome) || "interrupted".equals(outcome);
                publishEvent(failed ? "aborted" : "complete");
                if (!MainActivity.isVisible) {
                    maybeNotify(id, "turn:" + key,
                            failed ? "任务回合失败" : "任务回合完成", title);
                }
            }
        }

        boolean busy = !"idle".equals(activity);
        synchronized (sessions) { activeCount = countBusy(); }
        if (busy && !cur.subscribed) {
            cur.subscribed = true;
            sendSubscribe(ws, id);
        } else if (!busy && cur.subscribed) {
            cur.subscribed = false;
            sendUnsubscribe(ws, id);
        }
        notifySummary();
    }

    /** item 帧：只取能变成活动行的三类，其余（delta / 工具输出等）一律不看。 */
    private void handleItem(JSONObject msg) {
        String id = msg.optString("session_id", "");
        JSONObject item = msg.optJSONObject("item");
        if (id.isEmpty() || item == null) return;
        String text = activityText(item);
        if (text == null) return;
        synchronized (sessions) {
            Session s = sessions.get(id);
            if (s == null) return;
            s.activityText = text;
        }
        notifyActivityThrottled();
    }

    /**
     * 订阅回执里的后补数据：刚订阅时回合可能已经跑了一半，最后一个 item 就是
     * 当前活动行，先用它把显示补上，不必空等到下一个事件。
     */
    private void seedActivity(JSONObject msg) {
        String id = msg.optString("session_id", "");
        JSONArray turns = msg.optJSONArray("turns");
        if (id.isEmpty() || turns == null || turns.length() == 0) return;
        JSONObject turn = turns.optJSONObject(turns.length() - 1);
        if (turn == null || !"running".equals(turn.optString("status"))) return;
        JSONArray items = turn.optJSONArray("items");
        if (items == null) return;
        for (int i = items.length() - 1; i >= 0; i--) {
            JSONObject item = items.optJSONObject(i);
            if (item == null) continue;
            String text = activityText(item);
            if (text != null) {
                synchronized (sessions) {
                    Session s = sessions.get(id);
                    if (s != null) s.activityText = text;
                }
                notifyActivityThrottled();
                return;
            }
        }
    }

    /** task.list 替换整组运行中任务，task 增量维护单个任务的运行状态。 */
    private void handleTasks(JSONObject msg) {
        String id = msg.optString("session_id", "");
        if (id.isEmpty()) return;
        synchronized (sessions) {
            Session s = sessions.get(id);
            if (s == null) return;
            if ("task.list".equals(msg.optString("type", ""))) {
                s.runningTasks.clear();
                JSONArray tasks = msg.optJSONArray("tasks");
                for (int i = 0; tasks != null && i < tasks.length(); i++) {
                    JSONObject task = tasks.optJSONObject(i);
                    if (task == null) continue;
                    String taskId = task.optString("task_id", "");
                    if (!taskId.isEmpty() && "running".equals(task.optString("status", ""))) {
                        s.runningTasks.add(taskId);
                    }
                }
            } else {
                String taskId = msg.optString("task_id", "");
                if (taskId.isEmpty()) return;
                if ("running".equals(msg.optString("status", ""))) s.runningTasks.add(taskId);
                else s.runningTasks.remove(taskId);
            }
        }
        notifyActivityThrottled();
    }

    // ------------------------------------------------------------------
    // 订阅与发送
    // ------------------------------------------------------------------

    private void resubscribeBusy(WebSocket ws, long generation) {
        if (!isCurrentSocket(ws, generation)) return;
        List<String> ids = new ArrayList<>();
        synchronized (sessions) {
            for (Map.Entry<String, Session> entry : sessions.entrySet()) {
                if (!"idle".equals(entry.getValue().activity)) {
                    entry.getValue().subscribed = true;
                    ids.add(entry.getKey());
                }
            }
        }
        for (String id : ids) sendSubscribe(ws, id);
    }

    private void sendSubscribe(WebSocket ws, String sessionId) {
        try {
            sendJson(ws, new JSONObject()
                    .put("type", "subscribe")
                    .put("request_id", UUID.randomUUID().toString())
                    .put("session_id", sessionId));
        } catch (JSONException ignored) {}
    }

    private void sendUnsubscribe(WebSocket ws, String sessionId) {
        try {
            sendJson(ws, new JSONObject()
                    .put("type", "unsubscribe")
                    .put("request_id", UUID.randomUUID().toString())
                    .put("session_id", sessionId));
        } catch (JSONException ignored) {}
    }

    private static void sendJson(WebSocket ws, JSONObject json) {
        if (ws != null) ws.send(json.toString());
    }

    private Request authorize(HttpUrl url) {
        Request.Builder req = new Request.Builder().url(url);
        if (server.token != null && !server.token.isEmpty()) {
            req.header("Authorization", "Bearer " + server.token);
        }
        return req.build();
    }

    // ------------------------------------------------------------------
    // 活动行
    // ------------------------------------------------------------------

    /** 能从 item 得到活动行的三种类型；其他类型返回 null。 */
    private static String activityText(JSONObject item) {
        switch (item.optString("type", "")) {
            case "tool_call": {
                String name = item.optString("name", "工具");
                String preview = toolPreview(item);
                return preview.isEmpty() ? name : name + " · " + preview;
            }
            case "reasoning":
                return "思考中";
            case "assistant_message":
                return "输出中";
            default:
                return null;
        }
    }

    /** display 按工具种类给出不同的可读摘要，取第一个非空值。 */
    private static String toolPreview(JSONObject item) {
        JSONObject display = item.optJSONObject("display");
        if (display == null) return preview(item.optString("input_text", ""));
        switch (display.optString("kind", "")) {
            case "command": return preview(display.optString("command", ""));
            case "search": return preview(display.optString("query", ""));
            case "url_fetch": return preview(display.optString("url", ""));
            case "file_io": return preview(display.optString("path", ""));
            case "skill_call": return preview(display.optString("args", ""));
            default: return preview(display.optString("summary", ""));
        }
    }

    /** 命令预览：首个非空行截断到 80 字符，避免把整段脚本塞进界面。 */
    private static String preview(String text) {
        String firstLine = "";
        for (String line : text.split("\n", -1)) {
            String trimmed = line.trim();
            if (!trimmed.isEmpty()) { firstLine = trimmed; break; }
        }
        final int MAX = 80;
        return firstLine.length() <= MAX ? firstLine : firstLine.substring(0, MAX) + "…";
    }

    private static String titleOf(String title) {
        return title.isEmpty() || "null".equals(title) ? DEFAULT_TITLE : title;
    }

    private static String eventKey(JSONObject obj, JSONObject msg) {
        String key = obj.optString("updated_at", "");
        if (key.isEmpty()) key = msg.optString("event_created_at", "");
        return key;
    }

    private int countBusy() {
        int count = 0;
        for (Session s : sessions.values()) {
            if (!"idle".equals(s.activity)) count++;
        }
        return count;
    }

    /** 活动行更新频繁但界面同一时刻只显示一行，按 1s 节流重建摘要。 */
    private void notifyActivityThrottled() {
        long now = System.currentTimeMillis();
        if (now - lastActivityNotify >= ACTIVITY_NOTIFY_MS) {
            lastActivityNotify = now;
            notifySummary();
        }
    }
}
