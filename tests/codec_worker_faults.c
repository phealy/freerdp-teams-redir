#include "../vendor/webrtc-sys/src/codec_worker_protocol.h"

#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int exchange(void *buffer, size_t size, int sending) {
  unsigned char *cursor = buffer;
  while (size) {
    const ssize_t count =
        sending ? send(3, cursor, 1, MSG_NOSIGNAL) : recv(3, cursor, size, 0);
    if (count <= 0)
      return 0;
    cursor += count;
    size -= (size_t)count;
  }
  return 1;
}

int main(void) {
  const char *mode = getenv("LIBVA_DRIVER_NAME");
  if (!mode)
    return 1;
  struct tr_codec_request request;
  while (exchange(&request, sizeof(request), 0)) {
    struct tr_codec_reply reply = {.magic = TR_CODEC_MAGIC, .ok = 1};
    if (request.operation == TR_CODEC_DECODE_INIT) {
      if (!strcmp(mode, "partial-init")) {
        exchange(&reply, sizeof(reply) / 2, 1);
        return 0;
      }
      if (!strcmp(mode, "no-leaks"))
        reply.ok = !getenv("FREERDP_AAD_TOKEN_FD") &&
                   !getenv("TEAMS_REDIR_CANARY_AUTH_TOKEN") &&
                   fcntl(20, F_GETFD) < 0;
    } else {
      if (!strcmp(mode, "bad-count"))
        reply.count = TR_CODEC_OUTPUTS + 1;
      else if (!strcmp(mode, "bad-magic"))
        reply.magic = 0;
      else if (!strcmp(mode, "truncated")) {
        exchange(&reply, sizeof(reply) / 2, 1);
        return 0;
      } else if (strcmp(mode, "no-leaks")) {
        reply.count = 1;
        reply.outputs[0].width = 320;
        reply.outputs[0].height = 180;
        reply.outputs[0].size = tr_codec_i420_size(320, 180);
        reply.outputs[0].timestamp = request.timestamp;
        if (!strcmp(mode, "bad-size"))
          reply.outputs[0].size = UINT32_MAX;
        else if (!strcmp(mode, "bad-offset"))
          reply.outputs[0].offset = TR_CODEC_CAPACITY;
        else
          reply.outputs[0].timestamp = -1;
      }
    }
    if (!exchange(&reply, sizeof(reply), 1))
      break;
  }
  return 0;
}
