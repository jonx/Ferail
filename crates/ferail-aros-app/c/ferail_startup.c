/* SPDX-License-Identifier: MIT */
/* Copyright (c) 2026 John Knipper */

/*
 * ferail_startup.c - what the Ferail process needs from DOS before the GUI
 * boots, called first thing from the Rust `main`.
 *
 * Stack: GPUI's dispatch and layout recursion needs megabytes of stack; a
 * shell hands a command tens of kilobytes, and in AROS's single address
 * space an overflow corrupts neighbouring tasks (emul-handler and
 * graphics.library faults that point nowhere near Ferail). The command
 * declares its need in `__stack`: the C start-up allocates that stack and
 * moves to it before anything else runs, from a shell and from Workbench
 * alike, whatever the Stack setting or the icon's tooltype. The start-up
 * runs once: re-running the segment list (RunCommand on a larger stack) ran
 * the `.init_array` constructors a second time on the same data and GPUI
 * then refused its own actions as already registered.
 *
 * Requesters: a file manager probes paths and volumes as routine business
 * (and embedded code, sqlite's VFS path walk, probes names like "/System:");
 * with pr_WindowPtr = -1 DOS returns ERROR_DEVICE_NOT_MOUNTED instead of
 * blocking the task on a "Please insert volume" requester. The convention of
 * every Amiga file manager.
 */

#include <proto/dos.h>
#include <proto/exec.h>
#include <dos/dosextens.h>
#include <exec/tasks.h>

#define FERAIL_STACK_MIN (8ul << 20)

/* Read by the C start-up (compiler/startup/startup.c). */
ULONG __stack = 16ul << 20;

/* Started from the desktop, no console window opens for the messages on
 * standard error; the log and crash files in T: have them too. */
int __nostdiowin = 1;

/* 0 when the process runs on the stack it asked for; 20, with a line on the
 * console, on a system whose start-up did not provide it. */
int ferail_aros_check_stack(void)
{
    struct Task *me = FindTask(NULL);

    if ((unsigned long)((char *)me->tc_SPUpper - (char *)me->tc_SPLower) >= FERAIL_STACK_MIN)
        return 0;
    PutStr("Ferail: the system did not provide the 16 MB stack it asked for; "
           "run it after `Stack 16777216`\n");
    return 20;
}

void ferail_aros_prepare_process(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    me->pr_WindowPtr = (APTR)-1;
}
