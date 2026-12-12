/*
 * Drives the built add-in through FreeRDP's DVC plugin interface with a mock channel manager:
 * entry point, listeners, accepting a channel, a complete message in, the reply written back,
 * close and teardown. The module is dlopen'd, so this also checks the exported entry point.
 */

#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <freerdp/dvc.h>
#include <freerdp/freerdp.h>
#include <freerdp/settings.h>
#include <winpr/stream.h>
#ifdef HAVE_FREERDP_WTS_SERVICES
#include <freerdp/wts_services.h>
#include <winpr/synch.h>
#include <winpr/thread.h>
#include "../shim/video.h"
#endif

#define CHECK(cond)                                                                  \
	do                                                                               \
	{                                                                                \
		if (!(cond))                                                                 \
		{                                                                            \
			fprintf(stderr, "%s:%d: check failed: %s\n", __FILE__, __LINE__, #cond); \
			exit(1);                                                                 \
		}                                                                            \
	} while (0)

#define MAX_LISTENERS 4
#define MAX_WRITES 8

static struct
{
	char name[96];
	IWTSListenerCallback* cb;
} listeners[MAX_LISTENERS];
static int n_listeners;

typedef struct
{
	IWTSVirtualChannel iface;
	char written[MAX_WRITES][32768]; /* a createPeerConnection reply lists every codec */
	size_t written_len[MAX_WRITES];
	int n_written;
	int closed;
} MockChannel;

static UINT mock_write(IWTSVirtualChannel* ch, ULONG cb, const BYTE* buf, void* reserved)
{
	MockChannel* m = (MockChannel*)ch;
	(void)reserved;
	CHECK(m->n_written < MAX_WRITES && cb < sizeof(m->written[0]));
	memcpy(m->written[m->n_written], buf, cb);
	m->written[m->n_written][cb] = '\0';
	m->written_len[m->n_written++] = cb;
	return CHANNEL_RC_OK;
}

static UINT mock_close(IWTSVirtualChannel* ch)
{
	((MockChannel*)ch)->closed = 1;
	return CHANNEL_RC_OK;
}

static UINT mock_create_listener(IWTSVirtualChannelManager* mgr, const char* name, ULONG flags,
                                 IWTSListenerCallback* cb, IWTSListener** out)
{
	(void)mgr;
	(void)flags;
	(void)out;
	CHECK(n_listeners < MAX_LISTENERS);
	snprintf(listeners[n_listeners].name, sizeof(listeners[0].name), "%s", name);
	listeners[n_listeners++].cb = cb;
	return CHANNEL_RC_OK;
}

static IWTSPlugin* registered;
static rdpSettings* settings;
static rdpContext* context;

#ifdef HAVE_FREERDP_WTS_SERVICES
typedef struct
{
	wComBase com;
	IWTSBitmapRendererCallback* callback;
	BOOL removed;
} MockRenderer;

typedef struct
{
	wComBase com;
} MockRenderService;

static MockRenderService render_service;
static CRITICAL_SECTION render_lock;
static MockRenderer* latest_renderer;
static int active_renderers, delivered_frames;
static UINT64 last_mapping;
static DWORD rendered_width, rendered_height;
static BYTE rendered[256];
static BOOL rendered_alpha;

WINPR_COM_IUNKNOWN_THUNKS(MockRenderer, &IID_IWTSBitmapRenderer)
WINPR_COM_IUNKNOWN_THUNKS(MockRenderService, &IID_IWTSBitmapRenderService)

static HRESULT WINPR_COM_CALL mock_render(IWTSBitmapRenderer* self, GUID format, DWORD width,
                                          DWORD height, LONG stride, DWORD size, BYTE* pixels)
{
	(void)self;
	const GUID bgra = { 0 };
        const GUID argb = {0x00000015,
                           0x0000,
                           0x0010,
                           {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};
        CHECK(winpr_com_guid_equal(&format, &bgra) ||
              winpr_com_guid_equal(&format, &argb));
        CHECK(stride == (LONG)(width * 4));
	CHECK(size == width * height * 4 && size <= sizeof(rendered));
	EnterCriticalSection(&render_lock);
	memcpy(rendered, pixels, size);
        rendered_alpha = winpr_com_guid_equal(&format, &argb);
        rendered_width = width;
	rendered_height = height;
	delivered_frames++;
	LeaveCriticalSection(&render_lock);
	return S_OK;
}

static HRESULT WINPR_COM_CALL mock_statistics(IWTSBitmapRenderer* self,
                                              BITMAP_RENDERER_STATISTICS* statistics)
{
	(void)self;
	memset(statistics, 0, sizeof(*statistics));
	return S_OK;
}

static HRESULT WINPR_COM_CALL mock_remove(IWTSBitmapRenderer* self)
{
	MockRenderer* r = (MockRenderer*)self;
	EnterCriticalSection(&render_lock);
	if (!r->removed)
		active_renderers--;
	r->removed = TRUE;
	LeaveCriticalSection(&render_lock);
	return S_OK;
}

static void renderer_free(wComBase* object)
{
	MockRenderer* r = (MockRenderer*)object;
	(void)mock_remove((IWTSBitmapRenderer*)r);
	WINPR_COM_RELEASE(r->callback);
	free(r);
}

static const IWTSBitmapRendererVtbl renderer_vtbl = { .iunknown =
                                                          WINPR_COM_IUNKNOWN_ENTRIES(MockRenderer),
                                                      .Render = mock_render,
                                                      .GetRendererStatistics = mock_statistics,
                                                      .RemoveMapping = mock_remove };

static HRESULT WINPR_COM_CALL mock_get_renderer(IWTSBitmapRenderService* self, UINT64 mapping,
                                                IWTSBitmapRendererCallback* callback,
                                                IWTSBitmapRenderer** renderer)
{
	(void)self;
	MockRenderer* r = calloc(1, sizeof(*r));
	CHECK(r);
	winpr_com_base_init(&r->com, "MockRenderer", &renderer_vtbl.iunknown, renderer_free);
	r->callback = callback;
	WINPR_COM_ADDREF(callback);
	*renderer = (IWTSBitmapRenderer*)r;
	EnterCriticalSection(&render_lock);
	latest_renderer = r;
	last_mapping = mapping;
	active_renderers++;
	LeaveCriticalSection(&render_lock);
	return S_OK;
}

static const IWTSBitmapRenderServiceVtbl render_service_vtbl = {
	.iunknown = WINPR_COM_IUNKNOWN_ENTRIES(MockRenderService),
	.GetMappedRenderer = mock_get_renderer
};

static void service_free(wComBase* object)
{
	(void)object;
}

static void test_video_sink(void)
{
	tr_video_sink* sink = tr_video_sink_new(context);
	CHECK(sink);
	tr_video_state state = {
		.mapping_id = UINT64_C(9223415772510227732), .use_mapping = 1, .visible = 1, .fit = 1
	};
	tr_video_sink_control(sink, 55, &state);
	CHECK(active_renderers == 1 && last_mapping == state.mapping_id);
	const BYTE y[] = { 16, 235 }, uv[] = { 128 };
	tr_video_sink_frame(sink, 55, 2, 1, y, uv, uv);
	CHECK(delivered_frames == 1 && rendered_width == 2 && rendered_height == 1);
	CHECK(rendered[0] < 8 && rendered[4] > 245 && rendered[3] == 255);
	state.mirror = 1;
	tr_video_sink_control(sink, 55, &state);
	CHECK(rendered[0] > 245 && rendered[4] < 8);
	state.mirror = 0;
	tr_video_sink_control(sink, 55, &state);
	IWTSBitmapRendererCallback* cb = latest_renderer->callback;
	const WTS_RECT target = { 10, 20, 12, 23 };
	CHECK(SUCCEEDED(cb->lpVtbl->OnTargetSizeChanged(cb, target)));
	CHECK(rendered_width == 2 && rendered_height == 3);
	CHECK(rendered[0] == 0 && rendered[12] > 245 && rendered[16] == 0);
	state.fit = 0;
	tr_video_sink_control(sink, 55, &state);
	CHECK(rendered[4] > 245 && rendered[20] > 245);
	state.fit = 3;
	tr_video_sink_control(sink, 55, &state);
	const WTS_RECT larger = { 0, 0, 4, 3 };
	CHECK(SUCCEEDED(cb->lpVtbl->OnTargetSizeChanged(cb, larger)));
	CHECK(rendered_width == 4 && rendered_height == 3);
	CHECK(rendered[0] == 0 && rendered[24] > 245 && rendered[28] == 0);
        state.clip_enabled = 1;
        state.clip_left = -10;
        state.clip_top = 0;
        state.clip_right = 10;
        state.clip_bottom = 1;
        tr_video_sink_control(sink, 55, &state);
        CHECK(rendered_alpha && rendered[3] == 0 && rendered[19] == 255);
        state.mirror = 1;
        tr_video_sink_control(sink, 55, &state);
        CHECK(rendered_alpha && rendered[3] == 0 && rendered[19] == 255);
        const WTS_RECT shifted = {20, 30, 24, 33};
        CHECK(SUCCEEDED(cb->lpVtbl->OnTargetSizeChanged(cb, shifted)));
        CHECK(!rendered_alpha && rendered[3] == 255);
        state.clip_left = 20;
        state.clip_top = 30;
        state.clip_right = 24;
        state.clip_bottom = 33;
        tr_video_sink_control(sink, 55, &state);
        CHECK(rendered_alpha && rendered[3] == 0 && rendered[47] == 0);
        state.clip_enabled = 0;
        tr_video_sink_control(sink, 55, &state);
        CHECK(!rendered_alpha && rendered[3] == 255 && rendered[47] == 255);
        state.visible = 0;
	tr_video_sink_control(sink, 55, &state);
	CHECK(active_renderers == 0);
	const int hidden_frames = delivered_frames;
	tr_video_sink_frame(sink, 55, 2, 1, y, uv, uv);
	CHECK(delivered_frames == hidden_frames);
	state.visible = 1;
	state.mapping_id++;
	tr_video_sink_control(sink, 55, &state);
	CHECK(active_renderers == 1 && delivered_frames > hidden_frames);
	CHECK(last_mapping == state.mapping_id);
	tr_video_sink_control(sink, 55, NULL);
	CHECK(active_renderers == 0);
	tr_video_sink_free(sink);
}

typedef struct
{
	tr_video_sink* sink;
	uint32_t window;
	BOOL frames_only;
} VideoWorker;

static DWORD WINAPI video_worker(LPVOID arg)
{
	VideoWorker* worker = arg;
	const tr_video_state state = {
		.mapping_id = worker->window, .use_mapping = 1, .visible = 1, .fit = 1
	};
	const BYTE y[] = { 16, 235 }, uv[] = { 128 };
	for (size_t i = 0; i < 250; i++)
	{
		if (!worker->frames_only)
			tr_video_sink_control(worker->sink, worker->window, &state);
		tr_video_sink_frame(worker->sink, worker->window, 2, 1, y, uv, uv);
		if (!worker->frames_only)
			tr_video_sink_control(worker->sink, worker->window, NULL);
	}
	return 0;
}

static void test_parallel_video_sinks(void)
{
	tr_video_sink* sink = tr_video_sink_new(context);
	CHECK(sink);
	VideoWorker workers[] = { { sink, 55, FALSE }, { sink, 66, FALSE }, { sink, 55, TRUE } };
	HANDLE threads[3] = { 0 };
	for (size_t i = 0; i < ARRAYSIZE(threads); i++)
	{
		threads[i] = CreateThread(NULL, 0, video_worker, &workers[i], 0, NULL);
		CHECK(threads[i]);
	}
	CHECK(WaitForMultipleObjects(ARRAYSIZE(threads), threads, TRUE, 30000) == WAIT_OBJECT_0);
	for (size_t i = 0; i < ARRAYSIZE(threads); i++)
		CloseHandle(threads[i]);
	CHECK(active_renderers == 0);
	tr_video_sink_free(sink);
}
#endif

static rdpContext* ep_context(IDRDYNVC_ENTRY_POINTS* ep)
{
	(void)ep;
	return context;
}

static UINT ep_register(IDRDYNVC_ENTRY_POINTS* ep, const char* name, IWTSPlugin* p)
{
	(void)ep;
	CHECK(strcmp(name, "teams-redir") == 0);
	registered = p;
	return CHANNEL_RC_OK;
}

static IWTSPlugin* ep_get_plugin(IDRDYNVC_ENTRY_POINTS* ep, const char* name)
{
	(void)ep;
	(void)name;
	return NULL;
}

static rdpSettings* ep_settings(IDRDYNVC_ENTRY_POINTS* ep)
{
	(void)ep;
	return settings;
}

/* The core replies from its own thread, so wait for the reply to arrive. */
static void wait_for_writes(MockChannel* m, int n)
{
	for (int i = 0; i < 200 && m->n_written < n; i++)
	{
		struct timespec ts = { 0, 10 * 1000 * 1000 };
		nanosleep(&ts, NULL);
	}
	CHECK(m->n_written >= n);
}

static IWTSVirtualChannelCallback* connect_channel(const char* name, MockChannel* m)
{
	IWTSVirtualChannelCallback* cb = NULL;
	BOOL accept = FALSE;

	memset(m, 0, sizeof(*m));
	m->iface.Write = mock_write;
	m->iface.Close = mock_close;
	for (int i = 0; i < n_listeners; i++)
	{
		if (strcmp(listeners[i].name, name) == 0)
		{
			CHECK(listeners[i].cb->OnNewChannelConnection(listeners[i].cb, &m->iface, NULL, &accept,
			                                              &cb) == CHANNEL_RC_OK);
			CHECK(accept && cb);
			return cb;
		}
	}
	fprintf(stderr, "no listener for %s\n", name);
	exit(1);
}

static void send_message(IWTSVirtualChannelCallback* cb, const char* text, size_t len)
{
	wStream* s = Stream_New(NULL, len ? len : 1);
	CHECK(s);
	Stream_Write(s, text, len);
	Stream_SetPosition(s, 0);
	CHECK(cb->OnDataReceived(cb, s) == CHANNEL_RC_OK);
	Stream_Free(s, TRUE);
}

int main(int argc, char** argv)
{
	CHECK(argc == 2 || argc == 3);
	const BOOL video_only = argc == 2 && strcmp(argv[1], "--video-only") == 0;
	const BOOL embedded = video_only || (argc == 3 && strcmp(argv[2], "--embedded") == 0);
	void* lib = video_only ? NULL : dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
	if (!video_only && !lib)
	{
		fprintf(stderr, "dlopen: %s\n", dlerror());
		return 1;
	}
	PDVC_PLUGIN_ENTRY entry = video_only ? NULL : (PDVC_PLUGIN_ENTRY)dlsym(lib, "DVCPluginEntry");
	CHECK(video_only || entry);

	freerdp* instance = freerdp_new();
	CHECK(instance && freerdp_context_new(instance));
	context = instance->context;
	settings = context->settings;
#ifdef HAVE_FREERDP_WTS_SERVICES
	if (embedded)
	{
		InitializeCriticalSection(&render_lock);
		winpr_com_base_init(&render_service.com, "MockRenderService", &render_service_vtbl.iunknown,
		                    service_free);
		context->bitmapRenderService = (IWTSBitmapRenderService*)&render_service;
		test_video_sink();
		test_parallel_video_sinks();
	}
	if (video_only)
	{
		WINPR_COM_RELEASE(context->bitmapRenderService);
		context->bitmapRenderService = NULL;
		DeleteCriticalSection(&render_lock);
		freerdp_context_free(instance);
		freerdp_free(instance);
		puts("video bridge: ok");
		return 0;
	}
#endif
	CHECK(freerdp_settings_set_uint32(settings, FreeRDP_DesktopWidth, 1600));
	CHECK(freerdp_settings_set_uint32(settings, FreeRDP_DesktopHeight, 900));

	IDRDYNVC_ENTRY_POINTS ep = { 0 };
	ep.RegisterPlugin = ep_register;
	ep.GetPlugin = ep_get_plugin;
	ep.GetRdpSettings = ep_settings;
	ep.GetRdpContext = ep_context;
	CHECK(entry(&ep) == CHANNEL_RC_OK);
	CHECK(registered);

	IWTSVirtualChannelManager mgr = { 0 };
	mgr.CreateListener = mock_create_listener;
	CHECK(registered->Initialize(registered, &mgr) == CHANNEL_RC_OK);
	CHECK(n_listeners == 2);
	CHECK(registered->Connected(registered) == CHANNEL_RC_OK);

	/* cpc.1: VMHello in, ClientHello out (bare JSON, no NUL). */
	MockChannel cpc;
	IWTSVirtualChannelCallback* cpc_cb = connect_channel("com.microsoft.rdc.dvc.cpc.1", &cpc);
	const char* hello = "{\"contentType\":\"scpie\",\"messageName\":\"VMHello\",\"requestId\":11}";
	send_message(cpc_cb, hello, strlen(hello));
	wait_for_writes(&cpc, 1);
	CHECK(strstr(cpc.written[0], "\"messageName\":\"ClientHello\"") != NULL);
	CHECK(strstr(cpc.written[0], "\"requestId\":11") != NULL);
	CHECK(strstr(cpc.written[0], "\"rdClientProcuctName\":\"FreeRDP\"") != NULL);
	CHECK(cpc.written[0][cpc.written_len[0] - 1] == '}');

	/* webrtc.1: setVersionInfo is a notification (no rpcCallId) with its payload at the top level,
	 * as a real host sends it. It gets one NUL-terminated sessioninfo event and no response. */
	MockChannel web;
	IWTSVirtualChannelCallback* web_cb = connect_channel("com.microsoft.rdc.dvc.webrtc.1", &web);
	const char req[] = "{\"rpcObjectType\":\"RDWebRTCRedirector\",\"rpcName\":\"setVersionInfo\","
	                   "\"version\":{\"shim\":\"1.1.2602.23001\"},\"session\":{\"remoteApp\":false}"
	                   ",\"features\":{}}";
	send_message(web_cb, req, sizeof(req)); /* includes the NUL */
	wait_for_writes(&web, 1);
	CHECK(web.written[0][web.written_len[0] - 1] == '\0');
	CHECK(strstr(web.written[0], "\"rpcEventName\":\"sessioninfo\"") != NULL);
	CHECK(strstr(web.written[0], "\"width\":1600") != NULL);
	CHECK(strstr(web.written[0], "\"height\":900") != NULL);
	CHECK(strstr(web.written[0], "\"rpcObjectId\"") == NULL);
	CHECK(strstr(web.written[0], embedded ? "\"clipRectMode\":\"clipRegion\""
	                                      : "\"clipRectMode\":\"disabled\"") != NULL);

	/* The host opens several webrtc.1 connections at once; each is accepted and answered on its
	 * own connection, and replies are not mixed up. */
	MockChannel web2;
	IWTSVirtualChannelCallback* web2_cb = connect_channel("com.microsoft.rdc.dvc.webrtc.1", &web2);
	const char call[] =
	    "{\"rpcObjectType\":\"RTCPeerConnection\",\"rpcName\":\"addTrack\",\"rpcObjectId\":2,"
	    "\"rpcCallId\":9,\"rpcArgs\":[{\"trackRpcObjectId\":7}]}";
	send_message(web2_cb, call, sizeof(call));
	wait_for_writes(&web2, 1);
	CHECK(strstr(web2.written[0], "\"rpcCallId\":9") != NULL);
	CHECK(strstr(web2.written[0], "\"hr\":-2147024846") != NULL);
	CHECK(web.n_written == 1); /* untouched by the other connection's traffic */

	/* A peer connection goes through the real media engine in this process, next to FreeRDP's own
	 * OpenSSL: the reply carries libwebrtc's audio codecs and an offer comes back from it. */
	const char create[] =
	    "{\"rpcObjectType\":\"RTCPeerConnection\",\"rpcName\":\"createPeerConnection\","
	    "\"rpcObjectId\":3,\"rpcCallId\":10,\"rpcArgs\":[{\"sdpSemantics\":\"unified-plan\"},{}]}";
	send_message(web2_cb, create, sizeof(create));
	wait_for_writes(&web2, 2);
	CHECK(strstr(web2.written[1], "\"rpcCallId\":10") != NULL);
	CHECK(strstr(web2.written[1], "audio/opus") != NULL);
	CHECK(strstr(web2.written[1], "\"hr\":0") != NULL);
	const char offer[] = "{\"rpcObjectType\":\"RTCPeerConnection\",\"rpcName\":\"createOffer\","
	                     "\"rpcObjectId\":3,\"rpcCallId\":11,\"rpcArgs\":[]}";
	send_message(web2_cb, offer, sizeof(offer));
	wait_for_writes(&web2, 3);
	CHECK(strstr(web2.written[2], "\"rpcCallId\":11") != NULL);
	CHECK(strstr(web2.written[2], "\"type\":\"offer\"") != NULL);

#ifdef HAVE_FREERDP_WTS_SERVICES
	if (embedded)
	{
		const char element[] =
		    "{\"rpcObjectType\":\"MediaElement\",\"rpcObjectId\":55,"
		    "\"rpcCallId\":12,\"rpcName\":\"createMediaElement\","
		    "\"rpcArgs\":[\"video\",\"\",{\"left\":0,\"top\":0,\"right\":0,\"bottom\":0}]}";
		send_message(web_cb, element, sizeof(element));
		wait_for_writes(&web, 2);
		CHECK(active_renderers == 0);
		const char visibility[] = "{\"rpcObjectType\":\"MediaElement\",\"rpcObjectId\":55,"
		                          "\"rpcCallId\":13,\"rpcName\":\"notifyVisibilityChanged\","
		                          "\"rpcArgs\":[true,\"9223415772510227732\"]}";
		send_message(web_cb, visibility, sizeof(visibility));
		wait_for_writes(&web, 3);
		CHECK(strstr(web.written[2], "\"hr\":0") != NULL);
		CHECK(active_renderers == 1 && last_mapping == UINT64_C(9223415772510227732));
		const char shutdown[] = "{\"rpcObjectType\":\"MediaElement\",\"rpcObjectId\":55,"
		                        "\"rpcCallId\":14,\"rpcName\":\"shutdown\",\"rpcArgs\":[]}";
		send_message(web_cb, shutdown, sizeof(shutdown));
		wait_for_writes(&web, 4);
		CHECK(active_renderers == 0);
	}
#endif

	/* Close all; afterwards the channel can be accepted again. OnClose frees the callback. */
	CHECK(web_cb->OnClose(web_cb) == CHANNEL_RC_OK);
	CHECK(web2_cb->OnClose(web2_cb) == CHANNEL_RC_OK);
	CHECK(cpc_cb->OnClose(cpc_cb) == CHANNEL_RC_OK);
	MockChannel again;
	IWTSVirtualChannelCallback* again_cb =
	    connect_channel("com.microsoft.rdc.dvc.webrtc.1", &again);
	CHECK(again_cb->OnClose(again_cb) == CHANNEL_RC_OK);

	CHECK(registered->Disconnected(registered, 0) == CHANNEL_RC_OK);
	CHECK(registered->Terminated(registered) == CHANNEL_RC_OK); /* joins the dispatcher thread */
#ifdef HAVE_FREERDP_WTS_SERVICES
	CHECK(active_renderers == 0);
	if (embedded)
	{
		WINPR_COM_RELEASE(context->bitmapRenderService);
		context->bitmapRenderService = NULL;
		DeleteCriticalSection(&render_lock);
	}
#endif

	freerdp_context_free(instance);
	freerdp_free(instance);
	dlclose(lib);
	puts("shim_test: ok");
	return 0;
}
