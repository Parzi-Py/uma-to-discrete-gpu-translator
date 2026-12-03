using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace UmaTranslator
{
    internal static class NativeMethods
    {
        public const uint MEM_COMMIT = 0x1000;
        public const uint MEM_RESERVE = 0x2000;
        public const uint MEM_RELEASE = 0x8000;
        public const uint MEM_WRITE_WATCH = 0x200000;

        public const uint PAGE_NOACCESS = 0x01;
        public const uint PAGE_READONLY = 0x02;
        public const uint PAGE_READWRITE = 0x04;

        public const uint WRITE_WATCH_FLAG_RESET = 0x01;

        public const uint STATUS_ACCESS_VIOLATION = 0xC0000005;
        public const int EXCEPTION_CONTINUE_EXECUTION = -1;
        public const int EXCEPTION_CONTINUE_SEARCH = 0;

        public delegate int VectoredExceptionHandler(IntPtr exceptionInfo);

        [StructLayout(LayoutKind.Sequential)]
        public struct EXCEPTION_RECORD
        {
            public uint ExceptionCode;
            public uint ExceptionFlags;
            public IntPtr ExceptionRecord;
            public IntPtr ExceptionAddress;
            public uint NumberParameters;
            [MarshalAs(UnmanagedType.ByValArray, SizeConst = 15)]
            public UIntPtr[] ExceptionInformation;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct EXCEPTION_POINTERS
        {
            public IntPtr ExceptionRecord;
            public IntPtr ContextRecord;
        }

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern IntPtr VirtualAlloc(
            IntPtr lpAddress,
            UIntPtr dwSize,
            uint flAllocationType,
            uint flProtect);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool VirtualFree(
            IntPtr lpAddress,
            UIntPtr dwSize,
            uint dwFreeType);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern bool VirtualProtect(
            IntPtr lpAddress,
            UIntPtr dwSize,
            uint flNewProtect,
            out uint lpflOldProtect);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern uint GetWriteWatch(
            uint dwFlags,
            IntPtr lpBaseAddress,
            UIntPtr dwRegionSize,
            [Out] IntPtr[] lpAddresses,
            ref UIntPtr lpdwCount,
            out uint lpdwGranularity);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern uint ResetWriteWatch(
            IntPtr lpBaseAddress,
            UIntPtr dwRegionSize);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern IntPtr AddVectoredExceptionHandler(
            uint first,
            VectoredExceptionHandler handler);

        [DllImport("kernel32.dll", SetLastError = true)]
        public static extern uint RemoveVectoredExceptionHandler(
            IntPtr handle);

        [DllImport("kernel32.dll")]
        public static extern void RtlMoveMemory(
            IntPtr dest,
            IntPtr src,
            UIntPtr count);
    }

    public sealed class UmaMemoryPool : IDisposable
    {
        public const int PageSize = 4096;

        private readonly long _poolSize;
        private readonly int _pageCount;
        private readonly IntPtr _cpuBase;
        private readonly IntPtr _vramBase;
        private readonly object _syncLock = new object();
        private readonly bool[] _gpuDirtyPages;
        private readonly NativeMethods.VectoredExceptionHandler _vehDelegate;
        private IntPtr _vehHandle;
        private bool _disposed;

        // Telemetry counters
        public long PageFaultCount;
        public long BytesGpuToCpu;
        public long BytesCpuToGpu;
        public long SyncTicksGpuToCpu;
        public long SyncTicksCpuToGpu;
        public long ProtectTicks;

        public IntPtr CpuBaseAddress { get { return _cpuBase; } }
        public long SizeBytes { get { return _poolSize; } }

        public UmaMemoryPool(long sizeBytes)
        {
            if (sizeBytes <= 0 || (sizeBytes % PageSize) != 0)
            {
                throw new ArgumentException("Pool size must be a positive multiple of 4096.");
            }

            _poolSize = sizeBytes;
            _pageCount = (int)(sizeBytes / PageSize);
            _gpuDirtyPages = new bool[_pageCount];

            _cpuBase = NativeMethods.VirtualAlloc(
                IntPtr.Zero,
                new UIntPtr((ulong)sizeBytes),
                NativeMethods.MEM_RESERVE | NativeMethods.MEM_COMMIT | NativeMethods.MEM_WRITE_WATCH,
                NativeMethods.PAGE_READWRITE);

            if (_cpuBase == IntPtr.Zero)
            {
                throw new InvalidOperationException("VirtualAlloc failed for CPU pool. Win32 error: " + Marshal.GetLastWin32Error());
            }

            _vramBase = NativeMethods.VirtualAlloc(
                IntPtr.Zero,
                new UIntPtr((ulong)sizeBytes),
                NativeMethods.MEM_RESERVE | NativeMethods.MEM_COMMIT,
                NativeMethods.PAGE_READWRITE);

            if (_vramBase == IntPtr.Zero)
            {
                NativeMethods.VirtualFree(_cpuBase, UIntPtr.Zero, NativeMethods.MEM_RELEASE);
                throw new InvalidOperationException("VirtualAlloc failed for simulated VRAM pool.");
            }

            _vehDelegate = new NativeMethods.VectoredExceptionHandler(HandleVectoredException);
            _vehHandle = NativeMethods.AddVectoredExceptionHandler(1, _vehDelegate);
            if (_vehHandle == IntPtr.Zero)
            {
                Dispose();
                throw new InvalidOperationException("AddVectoredExceptionHandler failed.");
            }
        }

        public void ResetTelemetry()
        {
            Interlocked.Exchange(ref PageFaultCount, 0);
            Interlocked.Exchange(ref BytesGpuToCpu, 0);
            Interlocked.Exchange(ref BytesCpuToGpu, 0);
            Interlocked.Exchange(ref SyncTicksGpuToCpu, 0);
            Interlocked.Exchange(ref SyncTicksCpuToGpu, 0);
            Interlocked.Exchange(ref ProtectTicks, 0);
        }

        /// <summary>
        /// Simulates a GPU compute/render pass writing to a range in VRAM,
        /// then protecting the corresponding CPU pages with PAGE_NOACCESS.
        /// </summary>
        public void SimulateGpuWrite(long offsetBytes, long lengthBytes, uint seed)
        {
            long startPage = offsetBytes / PageSize;
            long endPage = (offsetBytes + lengthBytes + PageSize - 1) / PageSize;

            // Write deterministic pattern directly into simulated VRAM
            unsafe
            {
                uint* vramPtr = (uint*)_vramBase.ToPointer();
                long startWord = offsetBytes / 4;
                long wordCount = lengthBytes / 4;
                for (long i = 0; i < wordCount; i++)
                {
                    vramPtr[startWord + i] = (uint)(startWord + i) ^ seed;
                }
            }

            long t0 = Stopwatch.GetTimestamp();
            lock (_syncLock)
            {
                for (long p = startPage; p < endPage; p++)
                {
                    _gpuDirtyPages[p] = true;
                }

                IntPtr protectAddr = new IntPtr(_cpuBase.ToInt64() + startPage * PageSize);
                UIntPtr protectLen = new UIntPtr((ulong)((endPage - startPage) * PageSize));
                uint oldProtect;
                if (!NativeMethods.VirtualProtect(protectAddr, protectLen, NativeMethods.PAGE_NOACCESS, out oldProtect))
                {
                    throw new InvalidOperationException("VirtualProtect(PAGE_NOACCESS) failed: " + Marshal.GetLastWin32Error());
                }
            }
            long t1 = Stopwatch.GetTimestamp();
            Interlocked.Add(ref ProtectTicks, t1 - t0);
        }

        /// <summary>
        /// Uses Windows GetWriteWatch to upload only CPU-dirtied pages to VRAM.
        /// </summary>
        public int SyncCpuToGpuDirtyPages()
        {
            long t0 = Stopwatch.GetTimestamp();
            IntPtr[] dirtyAddresses = new IntPtr[_pageCount];
            UIntPtr count = new UIntPtr((ulong)_pageCount);
            uint granularity;

            uint status = NativeMethods.GetWriteWatch(
                NativeMethods.WRITE_WATCH_FLAG_RESET,
                _cpuBase,
                new UIntPtr((ulong)_poolSize),
                dirtyAddresses,
                ref count,
                out granularity);

            if (status != 0)
            {
                throw new InvalidOperationException("GetWriteWatch failed: " + Marshal.GetLastWin32Error());
            }

            int dirtyCount = (int)count.ToUInt64();
            long baseAddr = _cpuBase.ToInt64();
            long vramAddr = _vramBase.ToInt64();

            for (int i = 0; i < dirtyCount; i++)
            {
                long offset = dirtyAddresses[i].ToInt64() - baseAddr;
                IntPtr src = new IntPtr(baseAddr + offset);
                IntPtr dst = new IntPtr(vramAddr + offset);
                NativeMethods.RtlMoveMemory(dst, src, new UIntPtr((ulong)PageSize));
            }

            long t1 = Stopwatch.GetTimestamp();
            Interlocked.Add(ref BytesCpuToGpu, (long)dirtyCount * PageSize);
            Interlocked.Add(ref SyncTicksCpuToGpu, t1 - t0);
            return dirtyCount;
        }

        public void ResetCpuWriteWatch()
        {
            NativeMethods.ResetWriteWatch(_cpuBase, new UIntPtr((ulong)_poolSize));
        }

        public uint ReadUInt32FromCpu(long offsetBytes)
        {
            unsafe
            {
                byte* ptr = (byte*)_cpuBase.ToPointer();
                return *(uint*)(ptr + offsetBytes);
            }
        }

        public void WriteUInt32FromCpu(long offsetBytes, uint value)
        {
            unsafe
            {
                byte* ptr = (byte*)_cpuBase.ToPointer();
                *(uint*)(ptr + offsetBytes) = value;
            }
        }

        public uint ReadUInt32FromVram(long offsetBytes)
        {
            unsafe
            {
                byte* ptr = (byte*)_vramBase.ToPointer();
                return *(uint*)(ptr + offsetBytes);
            }
        }

        /// <summary>
        /// Naive baseline: copies the entire region from VRAM to CPU RAM unconditionally.
        /// </summary>
        public void NaiveFullReadback(long offsetBytes, long lengthBytes)
        {
            long t0 = Stopwatch.GetTimestamp();
            IntPtr src = new IntPtr(_vramBase.ToInt64() + offsetBytes);
            IntPtr dst = new IntPtr(_cpuBase.ToInt64() + offsetBytes);
            NativeMethods.RtlMoveMemory(dst, src, new UIntPtr((ulong)lengthBytes));
            long t1 = Stopwatch.GetTimestamp();
            Interlocked.Add(ref BytesGpuToCpu, lengthBytes);
            Interlocked.Add(ref SyncTicksGpuToCpu, t1 - t0);
        }

        /// <summary>
        /// Naive baseline: copies the entire region from CPU RAM to VRAM unconditionally.
        /// </summary>
        public void NaiveFullUpload(long offsetBytes, long lengthBytes)
        {
            long t0 = Stopwatch.GetTimestamp();
            IntPtr src = new IntPtr(_cpuBase.ToInt64() + offsetBytes);
            IntPtr dst = new IntPtr(_vramBase.ToInt64() + offsetBytes);
            NativeMethods.RtlMoveMemory(dst, src, new UIntPtr((ulong)lengthBytes));
            long t1 = Stopwatch.GetTimestamp();
            Interlocked.Add(ref BytesCpuToGpu, lengthBytes);
            Interlocked.Add(ref SyncTicksCpuToGpu, t1 - t0);
        }

        public void UnprotectAll()
        {
            lock (_syncLock)
            {
                uint oldProtect;
                NativeMethods.VirtualProtect(_cpuBase, new UIntPtr((ulong)_poolSize), NativeMethods.PAGE_READWRITE, out oldProtect);
                Array.Clear(_gpuDirtyPages, 0, _gpuDirtyPages.Length);
            }
        }

        private int HandleVectoredException(IntPtr exceptionInfoPtr)
        {
            NativeMethods.EXCEPTION_POINTERS ep = (NativeMethods.EXCEPTION_POINTERS)Marshal.PtrToStructure(
                exceptionInfoPtr, typeof(NativeMethods.EXCEPTION_POINTERS));

            NativeMethods.EXCEPTION_RECORD er = (NativeMethods.EXCEPTION_RECORD)Marshal.PtrToStructure(
                ep.ExceptionRecord, typeof(NativeMethods.EXCEPTION_RECORD));

            if (er.ExceptionCode != NativeMethods.STATUS_ACCESS_VIOLATION || er.NumberParameters < 2)
            {
                return NativeMethods.EXCEPTION_CONTINUE_SEARCH;
            }

            long faultAddress = (long)er.ExceptionInformation[1].ToUInt64();
            long baseAddr = _cpuBase.ToInt64();
            long endAddr = baseAddr + _poolSize;

            if (faultAddress < baseAddr || faultAddress >= endAddr)
            {
                return NativeMethods.EXCEPTION_CONTINUE_SEARCH;
            }

            long t0 = Stopwatch.GetTimestamp();
            long pageIndex = (faultAddress - baseAddr) / PageSize;
            long pageOffset = pageIndex * PageSize;

            lock (_syncLock)
            {
                IntPtr cpuPageAddr = new IntPtr(baseAddr + pageOffset);
                uint oldProtect;
                if (!NativeMethods.VirtualProtect(cpuPageAddr, new UIntPtr((ulong)PageSize), NativeMethods.PAGE_READWRITE, out oldProtect))
                {
                    return NativeMethods.EXCEPTION_CONTINUE_SEARCH;
                }

                if (_gpuDirtyPages[pageIndex])
                {
                    IntPtr vramPageAddr = new IntPtr(_vramBase.ToInt64() + pageOffset);
                    NativeMethods.RtlMoveMemory(cpuPageAddr, vramPageAddr, new UIntPtr((ulong)PageSize));
                    _gpuDirtyPages[pageIndex] = false;
                    Interlocked.Add(ref BytesGpuToCpu, PageSize);
                }
            }

            long t1 = Stopwatch.GetTimestamp();
            Interlocked.Increment(ref PageFaultCount);
            Interlocked.Add(ref SyncTicksGpuToCpu, t1 - t0);

            return NativeMethods.EXCEPTION_CONTINUE_EXECUTION;
        }

        public void Dispose()
        {
            if (_disposed) return;
            _disposed = true;

            if (_vehHandle != IntPtr.Zero)
            {
                NativeMethods.RemoveVectoredExceptionHandler(_vehHandle);
                _vehHandle = IntPtr.Zero;
            }
            if (_cpuBase != IntPtr.Zero)
            {
                NativeMethods.VirtualFree(_cpuBase, UIntPtr.Zero, NativeMethods.MEM_RELEASE);
            }
            if (_vramBase != IntPtr.Zero)
            {
                NativeMethods.VirtualFree(_vramBase, UIntPtr.Zero, NativeMethods.MEM_RELEASE);
            }
        }
    }

    internal static class Program
    {
        private static double TicksToMs(long ticks)
        {
            return (ticks * 1000.0) / Stopwatch.Frequency;
        }

        private static double TicksToUs(long ticks)
        {
            return (ticks * 1000000.0) / Stopwatch.Frequency;
        }

        private static string FormatJsonResult(
            string name,
            bool passed,
            double naiveMs,
            double translatorMs,
            double translationTimeMs,
            double avgFaultUs,
            long pageFaults,
            long naiveBytes,
            long translatorBytes)
        {
            double savedPct = naiveBytes > 0 ? (100.0 * (naiveBytes - translatorBytes) / naiveBytes) : 0.0;
            return string.Format(
                CultureInfo.InvariantCulture,
                "    {{\n" +
                "      \"test\": \"{0}\",\n" +
                "      \"passed\": {1},\n" +
                "      \"naive_time_ms\": {2:F3},\n" +
                "      \"translator_time_ms\": {3:F3},\n" +
                "      \"translation_sync_ms\": {4:F3},\n" +
                "      \"avg_fault_latency_us\": {5:F2},\n" +
                "      \"page_faults\": {6},\n" +
                "      \"naive_transfer_bytes\": {7},\n" +
                "      \"translator_transfer_bytes\": {8},\n" +
                "      \"pcie_traffic_saved_pct\": {9:F2}\n" +
                "    }}",
                name,
                passed ? "true" : "false",
                naiveMs,
                translatorMs,
                translationTimeMs,
                avgFaultUs,
                pageFaults,
                naiveBytes,
                translatorBytes,
                savedPct);
        }

        public static int Main(string[] args)
        {
            const long PoolSize = 128L * 1024L * 1024L; // 128 MB UMA Pool
            List<string> jsonResults = new List<string>();
            bool allPassed = true;

            using (UmaMemoryPool pool = new UmaMemoryPool(PoolSize))
            {
                // TEST A: GPU writes 64 MB, CPU reads 4 bytes (on-demand readback)
                {
                    const long RegionSize = 64L * 1024L * 1024L;
                    const uint Seed = 0xCAFEBABEu;
                    const long TargetOffset = 33L * 1024L * 1024L + 128L;

                    pool.ResetTelemetry();
                    pool.UnprotectAll();
                    long t0 = Stopwatch.GetTimestamp();
                    pool.SimulateGpuWrite(0, RegionSize, Seed);
                    pool.NaiveFullReadback(0, RegionSize);
                    uint naiveVal = pool.ReadUInt32FromCpu(TargetOffset);
                    long t1 = Stopwatch.GetTimestamp();
                    double naiveMs = TicksToMs(t1 - t0);
                    long naiveBytes = pool.BytesGpuToCpu;

                    pool.ResetTelemetry();
                    pool.UnprotectAll();
                    t0 = Stopwatch.GetTimestamp();
                    pool.SimulateGpuWrite(0, RegionSize, Seed);
                    uint transVal = pool.ReadUInt32FromCpu(TargetOffset);
                    t1 = Stopwatch.GetTimestamp();
                    double transMs = TicksToMs(t1 - t0);
                    double syncMs = TicksToMs(pool.SyncTicksGpuToCpu + pool.ProtectTicks);
                    double avgFaultUs = pool.PageFaultCount > 0 ? TicksToUs(pool.SyncTicksGpuToCpu) / pool.PageFaultCount : 0.0;
                    uint expected = (uint)(TargetOffset / 4) ^ Seed;
                    bool ok = (naiveVal == expected) && (transVal == expected) && (pool.PageFaultCount == 1);
                    allPassed &= ok;

                    jsonResults.Add(FormatJsonResult(
                        "TestA_GpuWrite_CpuRead4B",
                        ok, naiveMs, transMs, syncMs, avgFaultUs,
                        pool.PageFaultCount, naiveBytes, pool.BytesGpuToCpu));
                }

                // TEST B: CPU writes 2 pages in 64 MB buffer, GPU reads (GetWriteWatch)
                {
                    const long RegionSize = 64L * 1024L * 1024L;
                    const long Offset1 = 4096L * 10;
                    const long Offset2 = 4096L * 9000;

                    pool.UnprotectAll();
                    pool.ResetTelemetry();
                    pool.ResetCpuWriteWatch();

                    long t0 = Stopwatch.GetTimestamp();
                    pool.WriteUInt32FromCpu(Offset1, 0x11223344u);
                    pool.WriteUInt32FromCpu(Offset2, 0x55667788u);
                    pool.NaiveFullUpload(0, RegionSize);
                    long t1 = Stopwatch.GetTimestamp();
                    double naiveMs = TicksToMs(t1 - t0);
                    long naiveBytes = pool.BytesCpuToGpu;

                    pool.ResetTelemetry();
                    pool.ResetCpuWriteWatch();
                    t0 = Stopwatch.GetTimestamp();
                    pool.WriteUInt32FromCpu(Offset1, 0xAABBCCDDu);
                    pool.WriteUInt32FromCpu(Offset2, 0xEEFF0011u);
                    int dirtyPages = pool.SyncCpuToGpuDirtyPages();
                    t1 = Stopwatch.GetTimestamp();
                    double transMs = TicksToMs(t1 - t0);
                    double syncMs = TicksToMs(pool.SyncTicksCpuToGpu);
                    bool ok = (dirtyPages == 2)
                        && (pool.ReadUInt32FromVram(Offset1) == 0xAABBCCDDu)
                        && (pool.ReadUInt32FromVram(Offset2) == 0xEEFF0011u);
                    allPassed &= ok;

                    jsonResults.Add(FormatJsonResult(
                        "TestB_CpuWrite2Pages_GpuRead",
                        ok, naiveMs, transMs, syncMs, 0.0,
                        dirtyPages, naiveBytes, pool.BytesCpuToGpu));
                }

                // TEST C: 60-frame GPU-only render loop (32 MB/frame, CPU reads 0 bytes)
                {
                    const long FrameSize = 32L * 1024L * 1024L;
                    const int Frames = 60;

                    pool.UnprotectAll();
                    pool.ResetTelemetry();
                    long t0 = Stopwatch.GetTimestamp();
                    for (int f = 0; f < Frames; f++)
                    {
                        pool.SimulateGpuWrite(0, FrameSize, (uint)f);
                        pool.NaiveFullReadback(0, FrameSize);
                    }
                    long t1 = Stopwatch.GetTimestamp();
                    double naiveMs = TicksToMs(t1 - t0);
                    long naiveBytes = pool.BytesGpuToCpu;

                    pool.UnprotectAll();
                    pool.ResetTelemetry();
                    t0 = Stopwatch.GetTimestamp();
                    for (int f = 0; f < Frames; f++)
                    {
                        pool.SimulateGpuWrite(0, FrameSize, (uint)f);
                    }
                    t1 = Stopwatch.GetTimestamp();
                    double transMs = TicksToMs(t1 - t0);
                    double syncMs = TicksToMs(pool.ProtectTicks);
                    bool ok = (pool.BytesGpuToCpu == 0) && (pool.PageFaultCount == 0);
                    allPassed &= ok;

                    jsonResults.Add(FormatJsonResult(
                        "TestC_GpuOnly_60Frames_ZeroReadback",
                        ok, naiveMs, transMs, syncMs, 0.0,
                        pool.PageFaultCount, naiveBytes, pool.BytesGpuToCpu));
                }

                // TEST D: Multi-threaded concurrent CPU reads across GPU-written pages
                {
                    const long RegionSize = 16L * 1024L * 1024L;
                    const uint Seed = 0x13572468u;
                    const int ThreadCount = 4;
                    const int ReadsPerThread = 250;

                    pool.UnprotectAll();
                    pool.ResetTelemetry();
                    pool.SimulateGpuWrite(0, RegionSize, Seed);

                    bool threadErrors = false;
                    Thread[] threads = new Thread[ThreadCount];
                    long t0 = Stopwatch.GetTimestamp();
                    for (int t = 0; t < ThreadCount; t++)
                    {
                        int tid = t;
                        threads[t] = new Thread(delegate()
                        {
                            for (int i = 0; i < ReadsPerThread; i++)
                            {
                                long pageIdx = (tid * ReadsPerThread + i) % (RegionSize / UmaMemoryPool.PageSize);
                                long offset = pageIdx * UmaMemoryPool.PageSize + 16;
                                uint val = pool.ReadUInt32FromCpu(offset);
                                uint expected = (uint)(offset / 4) ^ Seed;
                                if (val != expected)
                                {
                                    threadErrors = true;
                                }
                            }
                        });
                        threads[t].Start();
                    }
                    for (int t = 0; t < ThreadCount; t++)
                    {
                        threads[t].Join();
                    }
                    long t1 = Stopwatch.GetTimestamp();
                    double transMs = TicksToMs(t1 - t0);
                    double syncMs = TicksToMs(pool.SyncTicksGpuToCpu + pool.ProtectTicks);
                    double avgFaultUs = pool.PageFaultCount > 0 ? TicksToUs(pool.SyncTicksGpuToCpu) / pool.PageFaultCount : 0.0;
                    bool ok = !threadErrors && (pool.PageFaultCount == ThreadCount * ReadsPerThread);
                    allPassed &= ok;

                    jsonResults.Add(FormatJsonResult(
                        "TestD_Concurrent_MultiThread_Faults",
                        ok, 0.0, transMs, syncMs, avgFaultUs,
                        pool.PageFaultCount, RegionSize, pool.BytesGpuToCpu));
                }
            }

            StringBuilder sb = new StringBuilder();
            sb.AppendLine("{");
            sb.AppendLine("  \"all_passed\": " + (allPassed ? "true" : "false") + ",");
            sb.AppendLine("  \"page_size_bytes\": 4096,");
            sb.AppendLine("  \"results\": [");
            for (int i = 0; i < jsonResults.Count; i++)
            {
                sb.Append(jsonResults[i]);
                sb.AppendLine(i < jsonResults.Count - 1 ? "," : "");
            }
            sb.AppendLine("  ]");
            sb.AppendLine("}");

            Console.WriteLine(sb.ToString());
            return allPassed ? 0 : 1;
        }
    }
}
