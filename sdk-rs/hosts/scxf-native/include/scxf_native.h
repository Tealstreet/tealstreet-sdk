/* C ABI of safe-cex-scxf-native (src/lib.rs). A session is not thread-safe:
 * its owner serializes calls. Results and the arena stay valid until the next
 * decode or free. Offsets index the arena. A session holds each section that
 * revision-2 patches apply to: feed it every frame of one stream, in order, and
 * reset it on every snapshot (README, Contract). */
#ifndef SCXF_NATIVE_H
#define SCXF_NATIVE_H

#include <stddef.h>
#include <stdint.h>

/* Defined by headers that decode revision-2 patches and declare
 * scxf_session_reset, so a binding built against an older header can tell. */
#define SCXF_NATIVE_SESSION_RESET 1

#ifdef __cplusplus
extern "C" {
#endif

typedef struct ScxfSession ScxfSession;

enum {
  SCXF_DECODED = 2, /* JSON and patch text are in the arena */
  SCXF_ERROR = 3,   /* read this section with the JS reader instead */
};

typedef struct ScxfSectionResult {
  uint16_t kind;
  uint8_t status;
  uint8_t reserved;
  uint32_t json_offset;
  uint32_t json_len;
  uint32_t patch_offset;
  uint32_t patch_len;
} ScxfSectionResult;

ScxfSession *scxf_session_new(void);
void scxf_session_free(ScxfSession *session);
/* The number of results, or -1 when the section table cannot be walked. Not a
 * frame validator: decode only frames `new Frame()` (wire.mjs) accepted. */
int32_t scxf_session_decode(ScxfSession *session, const uint8_t *frame, size_t len);
/* Forgets every held section, as on a snapshot. */
void scxf_session_reset(ScxfSession *session);
const ScxfSectionResult *scxf_session_results(const ScxfSession *session);
const uint8_t *scxf_session_arena(const ScxfSession *session);

#ifdef __cplusplus
}
#endif

#endif
