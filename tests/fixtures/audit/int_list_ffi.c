#include <assert.h>
#include <stdint.h>
#include <string.h>

typedef void (*ElementCallback)(int64_t);

/* Hosted native ABI, as defined by the production LppList. */
typedef struct {
    int64_t *data;
    int64_t len;
    int64_t cap;
    ElementCallback retain;
    ElementCallback drop;
} List;

extern List *lpp_list_new(void);
extern void lpp_list_push(List *, int64_t);
extern void lpp_arc_retain(void *);
extern void lpp_arc_release(void *);
extern int64_t get_int(List *, int64_t);
extern void set_int(List *, int64_t, int64_t);

static int64_t retained;
static int64_t dropped;
static void retain_value(int64_t value) { retained += value; }
static void drop_value(int64_t value) { dropped += value; }

int main(int argc, char **argv) {
    assert(argc == 2);
    if (strcmp(argv[1], "null_read") == 0) {
        return (int)get_int(NULL, 0);
    }
    if (strcmp(argv[1], "null_write") == 0) {
        set_int(NULL, 0, 42);
        return 0;
    }
    List *list = lpp_list_new();
    lpp_list_push(list, 7);
    list->retain = retain_value;
    list->drop = drop_value;
    /* L++ parameters consume a retained reference. */
    lpp_arc_retain(list);
    set_int(list, 0, 42);
    lpp_arc_retain(list);
    assert(retained == 42 && dropped == 7 && get_int(list, 0) == 42);
    lpp_arc_release(list);
    assert(dropped == 49);
}
