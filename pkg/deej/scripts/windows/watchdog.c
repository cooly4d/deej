// Build with MinGW: gcc -Os -s -municode -mwindows watchdog.c -o deej-watchdog.exe
#define _WIN32_WINNT 0x0601
#include <windows.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <wchar.h>

static void record(const char *message, DWORD pid, DWORD code) {
    WIN32_FILE_ATTRIBUTE_DATA info;
    const wchar_t *path = L"logs\\watchdog.log";
    if (GetFileAttributesExW(path, GetFileExInfoStandard, &info) &&
        (info.nFileSizeHigh || info.nFileSizeLow > 1024*1024))
        MoveFileExW(path, L"logs\\watchdog.log.previous", MOVEFILE_REPLACE_EXISTING);
    FILE *log = _wfopen(path, L"a");
    if (!log) return;
    SYSTEMTIME t;
    GetLocalTime(&t);
    fprintf(log, "%04u-%02u-%02u %02u:%02u:%02u %s pid=%lu code=0x%08lX\n",
        t.wYear,t.wMonth,t.wDay,t.wHour,t.wMinute,t.wSecond,message,pid,code);
    fclose(log);
}

// Only take a process snapshot on attachment, never during steady-state waits.
static HANDLE find_deej(const wchar_t *target) {
    HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snapshot == INVALID_HANDLE_VALUE) return NULL;
    PROCESSENTRY32W e = { .dwSize = sizeof(e) };
    HANDLE found = NULL;
    for (BOOL ok = Process32FirstW(snapshot,&e); ok; ok = Process32NextW(snapshot,&e)) {
        if (_wcsicmp(e.szExeFile,L"deej.exe")) continue;
        HANDLE p = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,FALSE,e.th32ProcessID);
        if (!p) continue;
        wchar_t path[MAX_PATH];
        DWORD size = MAX_PATH;
        if (QueryFullProcessImageNameW(p,0,path,&size) && !_wcsicmp(path,target)) {
            found = p;
            break;
        }
        CloseHandle(p);
    }
    CloseHandle(snapshot);
    return found;
}

static void ensure(void) {
    // The existing launcher handles the mutex, port readiness and log rotation.
    wchar_t exe[MAX_PATH];
    DWORD n=ExpandEnvironmentStringsW(L"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",exe,MAX_PATH);
    if (!n || n>MAX_PATH) return;
    wchar_t cmd[]=L"powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File .\\start-deej.ps1 -Mode Ensure";
    STARTUPINFOW si = { .cb = sizeof(si) };
    PROCESS_INFORMATION pi;
    if (!CreateProcessW(exe,cmd,NULL,NULL,FALSE,CREATE_NO_WINDOW,NULL,NULL,&si,&pi)) {
        record("launcher failed",0,GetLastError());
        return;
    }
    CloseHandle(pi.hThread);
    WaitForSingleObject(pi.hProcess,25000);
    CloseHandle(pi.hProcess);
}

int WINAPI wWinMain(HINSTANCE instance,HINSTANCE previous,PWSTR args,int show) {
    wchar_t dir[MAX_PATH], target[MAX_PATH];
    DWORD n=GetModuleFileNameW(NULL,dir,MAX_PATH);
    if (!n || n>=MAX_PATH) return 1;
    wchar_t *slash=wcsrchr(dir,L'\\');
    if (!slash) return 1;
    *slash=0;
    if (!SetCurrentDirectoryW(dir) || swprintf(target,MAX_PATH,L"%ls\\deej.exe",dir)<0) return 1;
    BOOL paused=FALSE;
    ULONGLONG nextLaunch=0;
    for (;;) {
        if (GetFileAttributesW(L".deej-paused")!=INVALID_FILE_ATTRIBUTES) {
            if (!paused) record("paused by tray Quit",0,0);
            paused=TRUE;
            Sleep(30000);
            continue;
        }
        paused=FALSE;
        HANDLE p=find_deej(target);
        if (!p) {
            ULONGLONG now=GetTickCount64();
            if (now<nextLaunch) {
                Sleep((DWORD)(nextLaunch-now));
                continue;
            }
            record("requesting Ensure",0,0);
            nextLaunch=now+30000;
            ensure();
            Sleep(500);
            continue;
        }
        DWORD pid=GetProcessId(p), code=0;
        record("monitoring",pid,0);
        DWORD result;
        do { result=WaitForSingleObject(p,30000); } while (result==WAIT_TIMEOUT);
        if (result==WAIT_OBJECT_0 && GetExitCodeProcess(p,&code))
            record("exited",pid,code);
        else
            record("wait failed",pid,GetLastError());
        CloseHandle(p);
        Sleep(2000);
    }
}
