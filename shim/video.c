#include "video.h"

#include <stdlib.h>
#include <string.h>
#include <freerdp/codec/color.h>
#include <freerdp/wts_services.h>
#include <libswscale/swscale.h>
#include <winpr/synch.h>

/* New headers must not make these optional services a runtime dependency. */
#pragma weak freerdp_get_plugin_service_provider
#pragma weak winpr_com_base_init
#pragma weak winpr_com_base_add_ref
#pragma weak winpr_com_base_release
#pragma weak winpr_com_base_query

#define TR_MAX_VIDEO 64
#define TR_MAX_FRAME 4096

typedef struct
{
	wComBase com;
	CRITICAL_SECTION lock;
	BOOL closed;
	uint32_t id;
	tr_video_state state;
	IWTSBitmapRenderer* renderer;
	struct SwsContext* converter;
	UINT32 width, height, targetWidth, targetHeight;
        INT32 targetLeft, targetTop;
        BYTE* source;
	BYTE* output;
	BYTE* mirrored;
	size_t sourceCapacity, outputCapacity, mirroredCapacity;
} TrVideoElement;

struct tr_video_sink
{
	CRITICAL_SECTION lock;
	IWTSBitmapRenderService* service;
	TrVideoElement* elements[TR_MAX_VIDEO];
};

static BOOL reserve(BYTE** buffer, size_t* capacity, size_t size)
{
	if (*capacity >= size)
		return TRUE;
	BYTE* next = realloc(*buffer, size);
	if (!next)
		return FALSE;
	*buffer = next;
	*capacity = size;
	return TRUE;
}

/* The upstream service accepts BGRA, not I420, fit or mirroring metadata. Prepare only
 * the element's bitmap here; FreeRDP owns placement, clipping and presentation. */
static void remove_renderer(TrVideoElement *e);

static HRESULT present(TrVideoElement* e)
{
	if (e->closed || !e->renderer || !e->width || !e->height)
		return S_FALSE;
        if (e->state.clip_enabled && (!e->targetWidth || !e->targetHeight))
          return S_FALSE;
        UINT32 width = e->targetWidth ? e->targetWidth : e->width;
	UINT32 height = e->targetHeight ? e->targetHeight : e->height;
	if (width > TR_MAX_FRAME || height > TR_MAX_FRAME)
	{
		const double scale = MIN((double)TR_MAX_FRAME / width, (double)TR_MAX_FRAME / height);
		width = MAX(1, (UINT32)(width * scale));
		height = MAX(1, (UINT32)(height * scale));
	}
	UINT32 sx = 0, sy = 0, sw = e->width, sh = e->height;
	UINT32 dx = 0, dy = 0, dw = width, dh = height;
	if (e->state.fit == 2) /* cover */
	{
		if ((UINT64)sw * height > (UINT64)sh * width)
			sw = MAX(1, (UINT32)((UINT64)sh * width / height));
		else
			sh = MAX(1, (UINT32)((UINT64)sw * height / width));
		sx = (e->width - sw) / 2;
		sy = (e->height - sh) / 2;
	}
	else if (e->state.fit != 0) /* contain, scale-down, none */
	{
		double scale = MIN((double)width / sw, (double)height / sh);
		if (e->state.fit == 3)
			scale = MIN(1.0, scale);
		else if (e->state.fit == 4)
			scale = 1.0;
		dw = MAX(1, (UINT32)(sw * scale));
		dh = MAX(1, (UINT32)(sh * scale));
		if (dw > width)
		{
			sx = (dw - width) / 2;
			sw = dw = width;
		}
		if (dh > height)
		{
			sy = (dh - height) / 2;
			sh = dh = height;
		}
		dx = (width - dw) / 2;
		dy = (height - dh) / 2;
	}
	const size_t size = (size_t)width * height * 4;
	if (!reserve(&e->output, &e->outputCapacity, size) ||
	    !freerdp_image_fill(e->output, PIXEL_FORMAT_BGRA32, width * 4, 0, 0, width, height,
	                        FreeRDPGetColor(PIXEL_FORMAT_BGRA32, 0, 0, 0, 255)))
		return E_OUTOFMEMORY;
	BOOL copied;
	if (sw == dw && sh == dh)
		copied = freerdp_image_copy(e->output, PIXEL_FORMAT_BGRA32, width * 4, dx, dy, dw, dh,
		                            e->source, PIXEL_FORMAT_BGRA32, e->width * 4, sx, sy, NULL, 0);
	else
		copied = freerdp_image_scale(e->output, PIXEL_FORMAT_BGRA32, width * 4, dx, dy, dw, dh,
		                             e->source, PIXEL_FORMAT_BGRA32, e->width * 4, sx, sy, sw, sh);
	if (!copied)
		return E_FAIL;
	BYTE* pixels = e->output;
	if (e->state.mirror)
	{
		if (!reserve(&e->mirrored, &e->mirroredCapacity, size))
			return E_FAIL;
		for (UINT32 row = 0; row < height; row++)
			for (UINT32 col = 0; col < width; col++)
				memcpy(e->mirrored + ((size_t)row * width + col) * 4,
				       e->output + ((size_t)row * width + width - col - 1) * 4, 4);
		pixels = e->mirrored;
	}
	const GUID bgra = { 0 };
        /* Media Foundation ARGB32: BGRA byte order with meaningful alpha. */
        const GUID argb = {0x00000015,
                           0x0000,
                           0x0010,
                           {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};
        BOOL alpha = FALSE;
        if (e->state.clip_enabled) {
          const INT64 l = MAX(0, MIN(e->targetWidth, (INT64)e->state.clip_left -
                                                         e->targetLeft));
          const INT64 t = MAX(
              0, MIN(e->targetHeight, (INT64)e->state.clip_top - e->targetTop));
          const INT64 r =
              MAX(0, MIN(e->targetWidth,
                         (INT64)e->state.clip_right - e->targetLeft));
          const INT64 b =
              MAX(0, MIN(e->targetHeight,
                         (INT64)e->state.clip_bottom - e->targetTop));
          if (r > l && b > t) {
            const UINT32 left = (UINT32)(l * width / e->targetWidth);
            const UINT32 top = (UINT32)(t * height / e->targetHeight);
            const UINT32 right =
                (UINT32)((r * width + e->targetWidth - 1) / e->targetWidth);
            const UINT32 bottom =
                (UINT32)((b * height + e->targetHeight - 1) / e->targetHeight);
            for (UINT32 row = top; row < bottom; row++)
              for (UINT32 col = left; col < right; col++)
                pixels[((size_t)row * width + col) * 4 + 3] = 0;
            alpha = TRUE;
          }
        }
        const HRESULT hr =
            e->renderer->lpVtbl->Render(e->renderer, alpha ? argb : bgra, width,
                                        height, width * 4, (DWORD)size, pixels);
        if (alpha && FAILED(hr))
          remove_renderer(e);
        return hr;
}

WINPR_COM_IUNKNOWN_THUNKS(TrVideoElement, &IID_IWTSBitmapRendererCallback)

static HRESULT WINPR_COM_CALL target_changed(IWTSBitmapRendererCallback* self, WTS_RECT rect)
{
	TrVideoElement* e = (TrVideoElement*)self;
	const INT64 width = (INT64)rect.right - rect.left;
	const INT64 height = (INT64)rect.bottom - rect.top;
	if (width <= 0 || height <= 0 || width > 16384 || height > 16384)
		return E_INVALIDARG;
	EnterCriticalSection(&e->lock);
	e->targetWidth = (UINT32)width;
	e->targetHeight = (UINT32)height;
        e->targetLeft = rect.left;
        e->targetTop = rect.top;
        const HRESULT hr = present(e);
	LeaveCriticalSection(&e->lock);
	return FAILED(hr) ? hr : S_OK;
}

static const IWTSBitmapRendererCallbackVtbl callback_vtbl = {
	.iunknown = WINPR_COM_IUNKNOWN_ENTRIES(TrVideoElement), .OnTargetSizeChanged = target_changed
};

static void element_free(wComBase* object)
{
	TrVideoElement* e = (TrVideoElement*)object;
	free(e->source);
	free(e->output);
	free(e->mirrored);
	sws_freeContext(e->converter);
	DeleteCriticalSection(&e->lock);
	free(e);
}

static void remove_renderer(TrVideoElement* e)
{
	if (!e->renderer)
		return;
	IWTSBitmapRenderer* renderer = e->renderer;
	e->renderer = NULL;
	(void)renderer->lpVtbl->RemoveMapping(renderer);
	WINPR_COM_RELEASE(renderer);
	e->targetWidth = e->targetHeight = 0;
}

tr_video_sink* tr_video_sink_new(rdpContext* context)
{
	if (!context || !freerdp_get_plugin_service_provider || !winpr_com_base_init ||
	    !winpr_com_base_add_ref || !winpr_com_base_release || !winpr_com_base_query)
		return NULL;
	IWTSPluginServiceProvider* provider = freerdp_get_plugin_service_provider(context);
	if (!provider)
		return NULL;
	wIUnknown* object = NULL;
	HRESULT hr = provider->lpVtbl->GetService(provider, RDCLIENT_BITMAP_RENDER_SERVICE, &object);
	WINPR_COM_RELEASE(provider);
	if (FAILED(hr) || !object)
		return NULL;
	IWTSBitmapRenderService* service = NULL;
	hr = WINPR_COM_QUERY_INTERFACE(object, &IID_IWTSBitmapRenderService, (void**)&service);
	WINPR_COM_RELEASE(object);
	if (FAILED(hr) || !service)
		return NULL;
	tr_video_sink* sink = calloc(1, sizeof(*sink));
	if (sink)
	{
		InitializeCriticalSection(&sink->lock);
		sink->service = service;
	}
	else
		WINPR_COM_RELEASE(service);
	return sink;
}

static TrVideoElement* acquire_element(tr_video_sink* sink, uint32_t window, BOOL create)
{
	EnterCriticalSection(&sink->lock);
	size_t slot = TR_MAX_VIDEO;
	for (size_t i = 0; i < TR_MAX_VIDEO; i++)
	{
		if (sink->elements[i] && sink->elements[i]->id == window)
		{
			slot = i;
			break;
		}
		if (!sink->elements[i])
			slot = i;
	}
	TrVideoElement* e = slot < TR_MAX_VIDEO ? sink->elements[slot] : NULL;
	if (!e && create && slot < TR_MAX_VIDEO)
	{
		e = calloc(1, sizeof(*e));
		if (e)
		{
			winpr_com_base_init(&e->com, "TeamsVideoElement", &callback_vtbl.iunknown,
			                    element_free);
			InitializeCriticalSection(&e->lock);
			e->id = window;
			sink->elements[slot] = e;
		}
	}
	if (e)
		WINPR_COM_ADDREF((IWTSBitmapRendererCallback*)e);
	LeaveCriticalSection(&sink->lock);
	return e;
}

void tr_video_sink_control(tr_video_sink* sink, uint32_t window, const tr_video_state* state)
{
	TrVideoElement* e = acquire_element(sink, window, state != NULL);
	if (!e)
		return;
	EnterCriticalSection(&e->lock);
	if (e->closed)
		goto out;
	if (!state)
	{
		e->closed = TRUE;
		remove_renderer(e);
		EnterCriticalSection(&sink->lock);
		for (size_t i = 0; i < TR_MAX_VIDEO; i++)
		{
			if (sink->elements[i] == e)
			{
				sink->elements[i] = NULL;
				WINPR_COM_RELEASE((IWTSBitmapRendererCallback*)e);
				break;
			}
		}
		LeaveCriticalSection(&sink->lock);
		goto out;
	}
	if (!state->visible || !state->use_mapping || e->state.mapping_id != state->mapping_id)
		remove_renderer(e);
	e->state = *state;
	if (state->visible && state->use_mapping && !e->renderer)
		(void)sink->service->lpVtbl->GetMappedRenderer(
		    sink->service, state->mapping_id, (IWTSBitmapRendererCallback*)e, &e->renderer);
	(void)present(e);
out:
	LeaveCriticalSection(&e->lock);
	WINPR_COM_RELEASE((IWTSBitmapRendererCallback*)e);
}

void tr_video_sink_frame(tr_video_sink* sink, uint32_t window, uint32_t width, uint32_t height,
                         const uint8_t* y, const uint8_t* u, const uint8_t* v)
{
	if (!width || !height || width > TR_MAX_FRAME || height > TR_MAX_FRAME || !y || !u || !v)
		return;
	TrVideoElement* e = acquire_element(sink, window, FALSE);
	if (!e)
		return;
	EnterCriticalSection(&e->lock);
	if (!e->closed)
	{
		const BYTE* planes[4] = { y, u, v, NULL };
		const int strides[4] = { (int)width, (int)((width + 1) / 2), (int)((width + 1) / 2), 0 };
		e->converter = sws_getCachedContext(e->converter, width, height, AV_PIX_FMT_YUV420P, width,
		                                    height, AV_PIX_FMT_BGRA, SWS_POINT, NULL, NULL, NULL);
		BYTE* output[4] = { NULL };
		const int output_stride[4] = { (int)(width * 4), 0, 0, 0 };
		if (e->converter && reserve(&e->source, &e->sourceCapacity, (size_t)width * height * 4) &&
		    (output[0] = e->source) &&
		    sws_scale(e->converter, planes, strides, 0, height, output, output_stride) ==
		        (int)height)
		{
			e->width = width;
			e->height = height;
			(void)present(e);
		}
	}
	LeaveCriticalSection(&e->lock);
	WINPR_COM_RELEASE((IWTSBitmapRendererCallback*)e);
}

void tr_video_sink_free(tr_video_sink* sink)
{
	if (!sink)
		return;
	for (size_t i = 0; i < TR_MAX_VIDEO; i++)
		if (sink->elements[i])
			tr_video_sink_control(sink, sink->elements[i]->id, NULL);
	WINPR_COM_RELEASE(sink->service);
	DeleteCriticalSection(&sink->lock);
	free(sink);
}
