import Foundation
import RuagentCore

/// Worker 活动回看的纯数据合并状态机与请求决策
/// (iphone-loading-design-20261203 §6, iphone-loading-remaining-20261208 §4,
/// 2026-12 复审修订)。
///
/// 这里全部是纯值类型和纯函数：没有连接、没有调度、没有 UI。一页
/// `worker/activity` 回包连同它对应请求的单调发起序号 `requestSeq`、
/// 请求方向与发出的 `before` 进入 `WorkerActivityMerger`；派生行解析、
/// 写入约束校验和条目投影是同一个文件里的纯函数；首次/向旧/检查新写入/
/// 重试/尾补的请求决定由 `WorkerLookbackLogic` 的静态纯函数给出；滚动
/// 意图的归并是 `WorkerLookbackScrollTrigger`。AppModel 只负责绑定连接
/// 身份、授权代、曝光代和单飞, 并且**在临时副本上完成合并+投影、全部
/// 通过才一次性提交** —— 坏新代和投影违背绝不污染已读的旧状态。

// MARK: - 协议常量

public enum WorkerLookbackProtocol {
    /// 单行上限 F = 16 KiB(协议常量, `src/worker/lookback/derived.rs`):
    /// 每个分片编码后(含转义和换行)不超过它。
    public static let fragmentLineBytes = 16 * 1024
    /// IEEE-754 安全整数上限 2^53 - 1: JSON 往返经 Double 的路径上
    /// 超过它的整数会静默失真, 协议边界一律拒绝。
    public static let safeIntegerMax: UInt64 = 9_007_199_254_740_991
    /// 整页字节硬上限 PAGE_MAX_BYTES = 64 KiB(协议常量): 分页预算
    /// 的最大值, 任何 `[b, e)` 超过它的回包都是非法的。
    public static let pageMaxBytes: UInt64 = 64 * 1024
}

// MARK: - 派生行片段

/// 一行派生片段 `{o, u, k, i, n, d}` 的解码形状 —— 与服务端
/// `src/worker/lookback/derived.rs` 的写出行格式逐字段对应：单元正文（工具为
/// `ToolActivity` 的 camelCase JSON，正文/思考为追加文字）在字符边界
/// 切成 `n` 片，`i` 为本片序号，`d` 为本片内容。
public struct WorkerDerivedFragment: Equatable, Sendable {
    public var o: UInt64
    public var u: UInt64
    public var k: String
    public var i: UInt64
    public var n: UInt64
    public var d: String

    private enum CodingKeys: String, CodingKey {
        case o, u, k, i, n, d
    }
}

extension WorkerDerivedFragment: Decodable {
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        o = try c.decode(UInt64.self, forKey: .o)
        u = try c.decode(UInt64.self, forKey: .u)
        k = try c.decode(String.self, forKey: .k)
        i = try c.decode(UInt64.self, forKey: .i)
        n = try c.decode(UInt64.self, forKey: .n)
        d = try c.decode(String.self, forKey: .d)
    }
}

/// 派生行解析与约束校验的失败原因。任何一个违反都使整份回看不可
/// 投影（设计 §6「手机按位置核对，违反即报错」）——绝不显示非法投影。
public enum WorkerLookbackProjectionError: Error, Equatable, Sendable {
    /// 一行不是合法的 `{o,u,k,i,n,d}` JSON（含种类不在词表内、
    /// `n < 1`、`i >= n` 或数字不是非负整数）。
    case malformedLine(String)
    /// 各序号单元 0 的 `o` 按写出次序必须严格递增。
    case unitZeroOrdinalsNotIncreasing
    /// 同一序号的单元按写出次序 `u` 必须严格递增。
    case unitNumbersRegressed
    /// 同一序号的单元种类必须一致（单元 0 定下种类）。
    case mixedKindsInOrdinal
    /// 同组 `(o, u)` 的片数 `n` 必须一致。
    case inconsistentFragmentCounts
    /// 同一 `(o, u, i)` 在区间内出现了两份 —— 相同内容的重复也不
    /// 合法: 服务端对每个单元的每一片只写一次。
    case conflictingFragments
    /// 一个单元的片不连续写出(`i` 非逐次 +1)、与其他单元交错, 或
    /// 切到别的单元时本单元未写到 `i == n - 1` —— 服务端对每个单元
    /// 连续依次写出 `i = 0…n-1` 后才切换, 离开后永不回到同一单元。
    case interleavedOrIncompleteUnits
    /// 工具单元的完整正文不能解码为 `Wire.WorkerTool`。
    case undecodableToolUnit
}

extension WorkerLookbackProjectionError: LocalizedError {
    public var errorDescription: String? {
        switch self {
        case .malformedLine:
            return "回看记录含无法解析的派生行"
        case .unitZeroOrdinalsNotIncreasing:
            return "回看记录的条目序号次序非法"
        case .unitNumbersRegressed:
            return "回看记录的单元次序非法"
        case .mixedKindsInOrdinal:
            return "回看记录的条目种类前后不一致"
        case .inconsistentFragmentCounts:
            return "回看记录的分片计数不一致"
        case .conflictingFragments:
            return "回看记录含内容冲突或重复的分片"
        case .interleavedOrIncompleteUnits:
            return "回看记录的单元分片次序非法"
        case .undecodableToolUnit:
            return "回看记录含无法解析的工具单元"
        }
    }
}

// MARK: - 分页合并

/// 一页回包被合并机拒绝的原因。
public enum WorkerLookbackMergeRejection: Error, Equatable, Sendable {
    /// 回包的字节区间或行格式非法（`b > e`、`e > end`、非空页没有
    /// 严密覆盖 `[b, e)`、行缺换行终止符、行超 F、数值超安全整数
    /// 上限、非零空页、或与请求方向/`before` 不符的响应边界）。
    case malformedPage(String)
    /// 同一 `(derived, position)` 收到了内容不同的两行。
    case conflictingLines(position: UInt64)
    /// 一条新行与已存的不同位置行在字节上交叠（同一合法代内不可能）。
    case overlappingLines(position: UInt64)
    /// 回包属于一个更旧请求发起的派生代 —— 整份丢弃，不触发换代。
    case staleGeneration
}

extension WorkerLookbackMergeRejection: LocalizedError {
    public var errorDescription: String? {
        switch self {
        case .malformedPage:
            return "回看分页回包格式非法"
        case .conflictingLines:
            return "回看记录含同位置内容冲突的行"
        case .overlappingLines:
            return "回看记录含字节交叠的行"
        case .staleGeneration:
            return "过期派生代的回包"
        }
    }
}

/// `merge` 的结果：接受（含换代）或整份丢弃（过期代）。
public enum WorkerLookbackMergeOutcome: Equatable, Sendable {
    /// 回包被接受：是否触发了换代（清空旧代、切换到新 `derived`）。
    case merged(generationReplaced: Bool)
    /// 回包属于过期派生代：按请求发起次序它被丢弃，不产生任何效果。
    case droppedStaleGeneration
}

/// 一段并入连续区间前的暂存页范围。
private struct StagedRange: Equatable, Sendable {
    var b: UInt64
    var e: UInt64
}

/// 按 `(derived, 字节位置)` 存行的分页合并机（设计 §6「分页」）。纯值
/// 类型：测试直接构造夹具驱动，AppModel 在**临时副本**上运行它, 合并
/// 与投影全部通过才一次性提交 —— 所以本机内部的落地顺序只追求正确,
/// 不需要防御半截状态; 但任何一步抛错都必须发生在调用方提交之前。
///
/// 不变量：
/// - 换代只按请求发起次序：回包的 `derived` 与当前代不同时，仅当
///   该请求的 `requestSeq` 严格大于建立当前代的请求序号才换代；否则
///   整份丢弃。旧请求的回包再晚到也不能触发换代。
/// - 展示只用一段连续区间 `[lo, hi)`：相接或重叠的页并入并扩展，
///   不相接的先暂存，中间补齐后级联并入。迟到的页只会延长区间，
///   绝不替换已并入的内容。
/// - 来源事实按整体响应采纳：当前代首个有效响应无条件采纳; 之后
///   取 `end` 最大（`end` 相同优先 `complete == true`, 再相同取
///   `readThrough` 最大, 仍相同取发起序号更晚）的那份响应**整份**,
///   绝不拼装服务端从未一起返回过的组合; 较小的 `end` 迟到绝不回退。
public struct WorkerActivityMerger: Sendable {

    /// 当前派生代（建立前为 nil）。
    public private(set) var derived: String?
    /// 建立当前代的请求发起序号。换代只允许更晚发起的请求。
    public private(set) var establishedRequestSeq: UInt64 = 0
    /// 是否已建立过派生代（首个有效响应建立 `[b, e)`，含空页 `[0, 0)`）。
    public var established: Bool { derived != nil }
    /// 本代全部已知行（并入的和暂存的都在此，按位置唯一）。
    private var lines: [UInt64: String] = [:]
    /// 已并入行的排序位置（交叠检测用）。
    private var sortedPositions: [UInt64] = []
    /// 连续区间 `[lo, hi)` —— 建立前为 nil。
    public private(set) var lo: UInt64?
    public private(set) var hi: UInt64?
    /// 暂不接壤、等待中间补齐的页范围。
    private var staged: [StagedRange] = []
    /// 本代的 `end`（committed length）。
    public private(set) var end: UInt64 = 0
    /// 当前来源事实是否已被采纳过（当前代的首个有效响应无条件采纳
    /// —— 哪怕 `end == 0, readThrough == 0, complete == false`）。
    public private(set) var hasEndFacts = false
    /// 采纳当前来源事实的那份响应的请求序号 —— 完全打平时更晚发起
    /// 的响应胜出（同一份事实的更晚观测）。
    public private(set) var endFactsRequestSeq: UInt64 = 0
    /// 取胜响应的 `readThrough`（毫秒时间）。
    public private(set) var readThrough: UInt64 = 0
    public private(set) var complete: Bool = false
    public private(set) var sourceMissing: Bool = false
    public private(set) var neverStarted: Bool = false
    public private(set) var sourceLen: UInt64?
    public private(set) var trailingPartial: Bool = false
    public private(set) var eventsTruncated: Bool = false
    public private(set) var sourceGap: Wire.WorkerSourceGap?

    public init() {}

    /// 换代检查的结果。
    private enum GenerationAdmission: Equatable {
        /// 同代响应：直接并入。
        case continued
        /// 首个响应建立代，或更晚发起的请求触发了换代。
        case replaced
        /// 过期派生代：整份丢弃。
        case dropped
    }

    // MARK: generation + end-fact merge

    /// 换代检查（只按请求发起次序，不看到达次序）：回包的 `derived`
    /// 与当前持有的不同时，仅当 `requestSeq > establishedRequestSeq`
    /// 才清空已存行和连续区间、切换到新 `derived` 并更新
    /// `establishedRequestSeq`；否则整份丢弃。旧请求的回包再晚到也
    /// 不能触发换代或污染新代。**只在页校验通过之后调用** —— 一份
    /// 格式非法的回包连换代资格都没有。
    /// 换代检查（只按请求发起次序，不看到达次序）——**只读判定,
    /// 不改任何状态** (终审: 纯机原子换代)。回包的 `derived` 与当
    /// 前持有的不同时，仅当 `requestSeq > establishedRequestSeq` 才
    /// 有资格换代；否则整份丢弃。旧请求的回包再晚到也不能触发换
    /// 代或污染新代。提交在 `applyGenerationAdmission`, 只在全部页
    /// 校验通过之后 —— 一份格式或内容非法的回包连换代资格都没有。
    private func checkGenerationAdmission(
        _ result: Wire.WorkerActivityResult, requestSeq: UInt64
    ) -> GenerationAdmission {
        guard let establishedDerived = derived else {
            return .replaced
        }
        if result.derived == establishedDerived {
            return .continued
        }
        guard requestSeq > establishedRequestSeq else {
            return .dropped
        }
        return .replaced
    }

    /// 换代的实际提交 —— 只在页格式与单页内容校验全部通过之后调
    /// 用: 清空旧代的已存行/连续区间/暂存/事实, 切换到新 `derived`。
    private mutating func applyGenerationAdmission(
        _ admission: GenerationAdmission,
        result: Wire.WorkerActivityResult, requestSeq: UInt64
    ) {
        guard admission == .replaced else { return }
        resetGeneration(derived: result.derived, requestSeq: requestSeq)
    }

    /// 换代：清空已存行、连续区间、暂存页与全部来源事实。
    private mutating func resetGeneration(derived newDerived: String, requestSeq: UInt64) {
        derived = newDerived
        establishedRequestSeq = requestSeq
        lines = [:]
        sortedPositions = []
        lo = nil
        hi = nil
        staged = []
        end = 0
        hasEndFacts = false
        endFactsRequestSeq = 0
        readThrough = 0
        complete = false
        sourceMissing = false
        neverStarted = false
        sourceLen = nil
        trailingPartial = false
        eventsTruncated = false
        sourceGap = nil
    }

    /// 来源事实的采纳（设计 §6 与原方案 §4 复审口径）：
    /// - 当前代首个有效响应（`!hasEndFacts`）**无条件**采纳完整事实
    ///   —— 包括 `end == 0, readThrough == 0, complete == false,
    ///   sourceMissing == true` 的全零形状, 它同样是服务器的真实回答;
    /// - 之后按整体比较：① `end` 更大的响应胜；② `end` 相等且
    ///   `complete` 不同, `complete == true` 的胜; ③ `end` 与
    ///   `complete` 都相等时 `readThrough` 更大的胜, 仍相等时发起
    ///   序号更晚的胜（同一份事实的更晚观测）。胜出时**整份替换**
    ///   全部来源事实 —— 绝不拼装服务端从未一起返回过的组合;
    /// - 较小的 `end` 迟到绝不回退任何一项。
    private mutating func adoptEndFacts(_ result: Wire.WorkerActivityResult,
                                        requestSeq: UInt64) {
        let wins: Bool
        if !hasEndFacts {
            wins = true
        } else if result.end != end {
            wins = result.end > end
        } else if result.complete != complete {
            wins = result.complete
        } else if result.readThrough != readThrough {
            wins = result.readThrough > readThrough
        } else {
            wins = requestSeq > endFactsRequestSeq
        }
        guard wins else { return }
        end = result.end
        hasEndFacts = true
        endFactsRequestSeq = requestSeq
        readThrough = result.readThrough
        complete = result.complete
        sourceMissing = result.sourceMissing
        neverStarted = result.neverStarted
        sourceLen = result.sourceLen
        trailingPartial = result.trailingPartial
        eventsTruncated = result.eventsTruncated
        sourceGap = result.sourceGap
    }

    // MARK: page validation + merge

    /// 合并一页回包。`requestSeq` 是该回包对应请求的发起次序（单调
    /// 递增，按发起而非到达）；`direction` 与 `beforeSent` 是请求的
    /// 方向与发出的 `before`, 用于核对响应边界。格式非法抛错 —— 调
    /// 用方按确定错误处理; 过期代返回 `.droppedStaleGeneration`, 不
    /// 产生任何效果。**先校验整页格式与响应边界, 再谈换代**: 一份
    /// 格式非法的回包既不能建行、不能推进事实, 也没有换代资格。
    @discardableResult
    public mutating func merge(
        _ result: Wire.WorkerActivityResult, requestSeq: UInt64,
        direction: WorkerLookbackDirection, beforeSent: UInt64?
    ) throws -> WorkerLookbackMergeOutcome {
        try validatePage(result, direction: direction, beforeSent: beforeSent)
        // 单页独立校验(复审: 坏暂存页不能混入同代缓存)—— 一页
        // 不相接时会落入暂存, 等待桥接页到达才并入; 若它本身就携
        // 带非法片段 JSON/写序违背/坏工具单元, 它会在暂存里潜伏到
        // 级联投影时才爆炸, 把同代重试卡死在旧坏行上。凡单页即可
        // 判定的非法, 入缓存前就拒绝 —— 这样的页绝不进 lines, 也
        // 绝不进 staged。区间内行位置已由 validatePage 严密铺满
        // [b, e), 恰是投影要求的输入形状。**必须在换代提交之前运
        // 行** (终审): 换代是 read-only 判定 + 提交两步, 任何校验
        // 失败都发生在提交前 —— 一份片号非法的新代回包绝不能清
        // 空已经读下的旧代。
        try validateStandaloneContent(result)
        let admission = checkGenerationAdmission(result, requestSeq: requestSeq)
        guard admission != .dropped else {
            return .droppedStaleGeneration
        }
        // 全部校验通过才提交换代 —— 纯合并机层面, 换代同样是原子
        // 的: 调用方即使绕过副本纪律直接调用 merge, 坏新代也绝不
        // 污染旧代。
        applyGenerationAdmission(admission, result: result, requestSeq: requestSeq)
        // 两阶段落地: 先把整页对所有已存行的冲突/交叠核完, 再统一
        // 插入 —— 一份被拒绝的回包绝不留下半插入的行, 也绝不推进
        // 任何 end 事实。同位置重复只存一份(合法重读), 同位置内容
        // 冲突即错; 不同位置的字节交叠在同一合法代内不可能(页级
        // 严密覆盖已保证页内互不相交, 这里只核对已存行)。
        var fresh: [(position: UInt64, raw: String)] = []
        fresh.reserveCapacity(result.lines.count)
        for line in result.lines {
            if let existing = lines[line.position] {
                // 逐字节相等才算同一行: Swift String 的规范等价会把
                // 不同字节序列(如组合字符的不同分解)误判为相同,
                // 而派生文件的行是字节级事实。
                if !existing.utf8.elementsEqual(line.raw.utf8) {
                    throw WorkerLookbackMergeRejection.conflictingLines(
                        position: line.position)
                }
                continue
            }
            try checkLineFits(position: line.position, raw: line.raw)
            fresh.append((line.position, line.raw))
        }
        for line in fresh {
            insertLine(position: line.position, raw: line.raw)
        }
        extendInterval(with: StagedRange(b: result.b, e: result.e))
        adoptEndFacts(result, requestSeq: requestSeq)
        return .merged(generationReplaced: admission == .replaced)
    }

    /// 严格页校验（对齐 `src/worker/lookback/derived.rs` 的分页器与协议常量）:
    /// - 溢出安全加法贯穿全部区间运算;
    /// - 位置/`end`/区间端点必须在 IEEE-754 安全整数范围内 —— 经
    ///   Double 的 JSON 往返之外, 超过 2^53-1 的整数会静默失真;
    /// - `b <= e <= end`;
    /// - 空页只允许 `b == 0 && e == 0`（服务端在 `before > 0` 且有
    ///   内容时每行 `<= F <= maxBytes`, 非开头必有行）;
    /// - 非空页每行必须以 `"\n"` 结尾、编码后不超过 F, 且逐行严密
    ///   覆盖 `[b, e)`;
    /// - 响应边界: `.tail` 必须 `e == end`(省略 before 即从 end 往前);
    ///   `.backward`/`.fill` 带 `before` 时必须 `e == before`。
    private func validatePage(
        _ result: Wire.WorkerActivityResult,
        direction: WorkerLookbackDirection, beforeSent: UInt64?
    ) throws {
        let safeMax = WorkerLookbackProtocol.safeIntegerMax
        guard result.end <= safeMax, result.b <= safeMax, result.e <= safeMax else {
            throw WorkerLookbackMergeRejection.malformedPage(
                "positions beyond the IEEE-754 safe integer bound")
        }
        guard result.b <= result.e, result.e <= result.end else {
            throw WorkerLookbackMergeRejection.malformedPage(
                "interval [\(result.b), \(result.e)) outside end \(result.end)")
        }
        // 协议硬上限: 整页字节数不超过 PAGE_MAX_BYTES = 64 KiB ——
        // 超过它的分页预算在服务器侧根本不存在。
        guard result.e - result.b <= WorkerLookbackProtocol.pageMaxBytes else {
            throw WorkerLookbackMergeRejection.malformedPage(
                "page of \(result.e - result.b) bytes exceeds PAGE_MAX_BYTES")
        }
        // 响应边界与请求上下文必须一致 —— 服务器永远回答请求的
        // exactly-before(合法行首时), 尾部读必然 e == end。
        switch direction {
        case .tail:
            guard result.e == result.end else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "tail page e \(result.e) != end \(result.end)")
            }
        case .backward, .fill:
            if let beforeSent, result.e != beforeSent {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "page e \(result.e) != requested before \(beforeSent)")
            }
        }
        if result.lines.isEmpty {
            guard result.b == 0, result.e == 0 else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "empty page outside the file start")
            }
            return
        }
        var expected = result.b
        for line in result.lines {
            guard line.position <= safeMax else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "line position beyond the safe integer bound")
            }
            guard line.position == expected else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "line at \(line.position), expected \(expected)")
            }
            let length = UInt64(line.raw.utf8.count)
            guard length > 0, length <= UInt64(WorkerLookbackProtocol.fragmentLineBytes) else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "line of \(length) bytes outside (0, F]")
            }
            guard line.raw.hasSuffix("\n") else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "line without the newline terminator")
            }
            let (sum, overflow) = expected.addingReportingOverflow(length)
            guard !overflow, sum <= safeMax else {
                throw WorkerLookbackMergeRejection.malformedPage(
                    "line extent overflows")
            }
            expected = sum
        }
        guard expected == result.e else {
            throw WorkerLookbackMergeRejection.malformedPage(
                "lines end at \(expected), not \(result.e)")
        }
    }

    /// 单页独立内容校验: 本页的行在投影语义下自洽 —— 片段 JSON
    /// 合法、种类/片号/n 约束成立、连续写序成立、完整工具单元可
    /// 解码、若 `b == 0` 首行必须 `i == 0`(投影已含此规则)。区间
    /// 两端的截断形状在单页语境下同样合法(位置 > 0 的首行可从
    /// `i > 0` 起; 末尾单元可停在 `< n-1`), 所以合法分页绝不误伤。
    private func validateStandaloneContent(
        _ result: Wire.WorkerActivityResult
    ) throws {
        guard !result.lines.isEmpty else { return }
        let pageLines = result.lines.map { (position: $0.position, raw: $0.raw) }
        do {
            _ = try WorkerLookbackProjection.project(lines: pageLines)
        } catch let error as WorkerLookbackProjectionError {
            throw WorkerLookbackMergeRejection.malformedPage(
                "single-page content invalid: \(error)")
        }
    }

    /// 桥接级联后投影失败时的止损(复审: 避免同代重试卡在旧暂存
    /// 坏行上): 连续区间 `[lo, hi)` 本身保持有效 —— 并入它的每一
    /// 页都经过单页校验且区间内的投影曾经成立; 但尚未并入的暂存
    /// 页连同它们的行**整体丢弃**(行与暂存范围一起清, 不留孤儿),
    /// 同代重试得以重新读回那些范围, 而不是永远撞上同一份坏字节。
    public mutating func discardStaged() {
        staged = []
        guard let lo, let hi else {
            lines = [:]
            sortedPositions = []
            return
        }
        var keptLines: [UInt64: String] = [:]
        var keptPositions: [UInt64] = []
        for position in sortedPositions where position >= lo && position < hi {
            keptPositions.append(position)
            keptLines[position] = lines[position]
        }
        lines = keptLines
        sortedPositions = keptPositions
    }

    /// 字节交叠核对（两阶段落地的第一阶段, 纯读不写）：新行与
    /// 相邻的已存行在字节上交叠即错。页级严密覆盖已排除页内相交,
    /// 所以只需核对全局已存行。全部区间运算溢出安全。
    private func checkLineFits(position: UInt64, raw: String) throws {
        let length = UInt64(raw.utf8.count)
        let (lineEnd, overflow) = position.addingReportingOverflow(length)
        guard !overflow else {
            throw WorkerLookbackMergeRejection.overlappingLines(position: position)
        }
        if let successorIndex = sortedPositions.firstIndex(where: { $0 >= position }) {
            let successor = sortedPositions[successorIndex]
            if successor != position, lineEnd > successor {
                throw WorkerLookbackMergeRejection.overlappingLines(position: position)
            }
            if successorIndex > 0 {
                let predecessor = sortedPositions[successorIndex - 1]
                let (predecessorEnd, predOverflow) = predecessor.addingReportingOverflow(
                    UInt64(lines[predecessor]?.utf8.count ?? 0))
                if !predOverflow, predecessorEnd > position {
                    throw WorkerLookbackMergeRejection.overlappingLines(position: position)
                }
            }
        } else if let predecessor = sortedPositions.last {
            let (predecessorEnd, predOverflow) = predecessor.addingReportingOverflow(
                UInt64(lines[predecessor]?.utf8.count ?? 0))
            if !predOverflow, predecessorEnd > position {
                throw WorkerLookbackMergeRejection.overlappingLines(position: position)
            }
        }
    }

    /// 存一行新行（第二阶段, 调用方已完成全部核对）：按序插入。
    private mutating func insertLine(position: UInt64, raw: String) {
        if let successorIndex = sortedPositions.firstIndex(where: { $0 >= position }) {
            sortedPositions.insert(position, at: successorIndex)
        } else {
            sortedPositions.append(position)
        }
        lines[position] = raw
    }

    /// 把一页范围 `[b, e)` 并入连续区间：相接或重叠才并入并扩展，
    /// 否则暂存；扩展后循环级联并入已接壤的暂存页。迟到的旧页只会
    /// 延长区间，绝不替换已并入的内容（内容按位置唯一且冲突即错，
    /// 所以「延长」是唯一的形状）。
    private mutating func extendInterval(with range: StagedRange) {
        if lo == nil || hi == nil {
            // 首份有效响应建立连续区间（空页 `[0, 0)` 记为 `[0, 0)`）。
            lo = range.b
            hi = range.e
        }
        if range.b <= hi! && range.e >= lo! {
            lo = min(lo!, range.b)
            hi = max(hi!, range.e)
        } else {
            staged.append(range)
        }
        // 级联：扩展后的区间可能接上早先暂存的页，循环到不动点。
        var moved = true
        while moved {
            moved = false
            var remaining: [StagedRange] = []
            for candidate in staged {
                if candidate.b <= hi! && candidate.e >= lo! {
                    lo = min(lo!, candidate.b)
                    hi = max(hi!, candidate.e)
                    moved = true
                } else {
                    remaining.append(candidate)
                }
            }
            staged = remaining
        }
    }

    /// 连续区间内按位置升序的全部行 —— 投影的输入。区间内的行在
    /// 合法数据下严密铺满 `[lo, hi)`（合并期已用交叠/冲突检测和页
    /// 级严密覆盖联合保证）；投影按位置链式校验，断裂即报错。
    public func mergedLines() -> [(position: UInt64, raw: String)] {
        guard let lo, let hi else { return [] }
        return sortedPositions
            .filter { $0 >= lo && $0 < hi }
            .map { ($0, lines[$0] ?? "") }
    }

    /// 区间内行是否从 `lo` 起链式铺满到 `hi`（无缺无叠, 溢出安全）。
    public func tilesContinuously() -> Bool {
        guard let lo, let hi else { return true }
        var cursor = lo
        for position in sortedPositions where position >= lo && position < hi {
            guard position == cursor else { return false }
            let (next, overflow) = cursor.addingReportingOverflow(
                UInt64(lines[position]?.utf8.count ?? 0))
            guard !overflow else { return false }
            cursor = next
        }
        return cursor == hi
    }
}

// MARK: - 派生行解析与投影

/// 一条投影出的回看条目：按 `o` 升序排列，UI 按序渲染。
public struct WorkerLookbackEntry: Equatable, Sendable {
    /// 派生序号 —— 条目身份，前插/原位替换都不改变它。
    public var ordinal: UInt64
    /// 与实时条目同形的展示内容（回看只有 text/thinking/tool 三种；
    /// notice 是运行时生成，不在来源里）。
    public var content: Wire.WorkerActivityEntry
}

public enum WorkerLookbackProjection {

    /// 一行派生片段的严格解析：去掉换行终止符后必须是合法的
    /// `{o,u,k,i,n,d}`，种类限 `tool|text|thinking`，`n >= 1`、
    /// `0 <= i < n`。
    public static func parseFragment(position: UInt64, raw: String) throws -> WorkerDerivedFragment {
        var text = raw
        if text.hasSuffix("\n") { text.removeLast() }
        guard let data = text.data(using: .utf8) else {
            throw WorkerLookbackProjectionError.malformedLine("not utf8")
        }
        let fragment: WorkerDerivedFragment
        do {
            fragment = try JSONDecoder().decode(WorkerDerivedFragment.self, from: data)
        } catch {
            throw WorkerLookbackProjectionError.malformedLine("invalid json at \(position)")
        }
        guard fragment.k == "tool" || fragment.k == "text" || fragment.k == "thinking" else {
            throw WorkerLookbackProjectionError.malformedLine("unknown kind \(fragment.k)")
        }
        guard fragment.n >= 1, fragment.i < fragment.n else {
            throw WorkerLookbackProjectionError.malformedLine(
                "fragment \(fragment.i) of \(fragment.n)")
        }
        return fragment
    }

    /// 把连续区间的全部行投影成条目列表（按 `o` 升序）。写出规律
    /// 紧贴 `src/worker/lookback/derived.rs:431-510` 的真实写者:
    /// - 每个单元 `(o, u)` 的片连续依次写出 `i = 0, 1, …, n-1` 之后
    ///   才切换到下一单元; 离开一个单元后**永不**回到它;
    /// - 跨不同 `o` 时允许工具重开回来写旧 `o` 的更大 `u`（如
    ///   `(0,0) → (1,0) → (0,1)` 完全合法）;
    /// - 各序号单元 0 的 `o` 按写出次序严格递增; 同一序号的 `u`
    ///   严格递增; 同一序号一个种类; 同 `(o, u)` 一个 `n`;
    /// - 区间两端允许截断: 最开头的单元可从 `i > 0` 起(必须连续到
    ///   `n-1` 或区间尾), 最末尾的单元可停在 `< n-1`; 但只要中间
    ///   切到别的单元, 离开的单元必须已写到 `i == n - 1`;
    /// - 同一 `(o, u, i)` 在区间内出现两次即非法 —— 相同内容的
    ///   重复也不例外: 服务端每片只写一次。
    /// 任一违反立即抛错 —— 整份回看报错, 绝不显示非法投影。
    public static func project(
        lines: [(position: UInt64, raw: String)]
    ) throws -> [WorkerLookbackEntry] {
        // 区间内行必须链式铺满：无缺无叠（合并期的严密覆盖与
        // 交叠检测联合保证这一点，投影再核对一次 —— 非法投影绝不显示）。
        if let first = lines.first {
            var cursor = first.position
            for line in lines {
                guard line.position == cursor else {
                    throw WorkerLookbackProjectionError.malformedLine("position gap")
                }
                let (next, overflow) = cursor.addingReportingOverflow(
                    UInt64(line.raw.utf8.count))
                guard !overflow else {
                    throw WorkerLookbackProjectionError.malformedLine("position overflow")
                }
                cursor = next
            }
        }

        struct UnitKey: Hashable {
            var o: UInt64
            var u: UInt64
        }
        struct FragmentFact {
            var k: String
            var i: UInt64
            var n: UInt64
            var d: String
        }
        var groups: [UnitKey: [UInt64: FragmentFact]] = [:]
        var kindOfOrdinal: [UInt64: String] = [:]
        var nOfUnit: [UnitKey: UInt64] = [:]
        var maxUOfOrdinal: [UInt64: UInt64] = [:]
        var maxU0Ordinal: UInt64? = nil
        /// 已离开、永不可再回来的单元。
        var leftUnits: Set<UnitKey> = []
        /// 当前正在连续写出中的单元及其上一片号。
        var currentUnit: UnitKey?
        var currentPrevI: UInt64 = 0

        var isFirstLine = true
        for line in lines {
            let fragment = try parseFragment(position: line.position, raw: line.raw)
            let key = UnitKey(o: fragment.o, u: fragment.u)

            // 文件开头的截断只能是「没有截断」: 连续区间若从字节 0
            // 开始, 首行绝不允许是 i > 0 的片中段 —— 位置 0 之前不
            // 存在任何字节, 该片前面的分片无处可去。只有 first.
            // position > 0 才允许首单元从 i > 0 起(分页截断)。
            if isFirstLine, line.position == 0, fragment.i != 0 {
                throw WorkerLookbackProjectionError.interleavedOrIncompleteUnits
            }
            isFirstLine = false

            // 归组:n 一致; 同 (o, u, i) 重复出现即非法 —— 服务端每片
            // 只写一次, 相同内容的重复也是违背。
            if let knownN = nOfUnit[key], knownN != fragment.n {
                throw WorkerLookbackProjectionError.inconsistentFragmentCounts
            }
            nOfUnit[key] = fragment.n
            var facts = groups[key] ?? [:]
            if facts[fragment.i] != nil {
                throw WorkerLookbackProjectionError.conflictingFragments
            }
            facts[fragment.i] = FragmentFact(
                k: fragment.k, i: fragment.i, n: fragment.n, d: fragment.d)
            groups[key] = facts

            // 种类: 同一序号一个种类（首个出现的定下）。
            if let known = kindOfOrdinal[fragment.o] {
                if known != fragment.k {
                    throw WorkerLookbackProjectionError.mixedKindsInOrdinal
                }
            } else {
                kindOfOrdinal[fragment.o] = fragment.k
            }

            if currentUnit == key {
                // 同一单元连续写出: 片号必须严格逐次 +1。
                guard fragment.i == currentPrevI + 1 else {
                    throw WorkerLookbackProjectionError.interleavedOrIncompleteUnits
                }
                currentPrevI = fragment.i
            } else {
                // 切换到别的单元: 当前单元必须已写满 `i == n - 1`
                // (区间最末尾的单元不会被切换, 天然豁免); 离开的单元
                // 永不回来。
                if let current = currentUnit {
                    guard let factsNow = groups[current],
                          let lastFact = factsNow[currentPrevI],
                          currentPrevI == lastFact.n - 1
                    else {
                        throw WorkerLookbackProjectionError.interleavedOrIncompleteUnits
                    }
                    leftUnits.insert(current)
                }
                guard !leftUnits.contains(key) else {
                    throw WorkerLookbackProjectionError.interleavedOrIncompleteUnits
                }
                // 新单元的首片: 只有区间最开头允许从 i > 0 起(截断),
                // 其余切换进来的单元必须从 i == 0 开始 —— 这由「片号
                // 严格逐次 +1」和「切换前必须写满」联合间接保证了吗?
                // 不: 首片可以是任何 i, 但若它不是 i == 0 而此单元又
                // 不是区间的第一个单元, 说明它前面的片要么在区间外
                // (合法截断只发生在区间开头)要么根本不存在 —— 后者
                // 无法区分。按服务端连续写出的规律, 区间中间的单元
                // 必然从 i == 0 开始: 拒绝中间的 i > 0 首片。
                if currentUnit != nil, fragment.i != 0 {
                    throw WorkerLookbackProjectionError.interleavedOrIncompleteUnits
                }
                // 次序约束 1: 各序号单元 0 的 o 严格递增 —— 同一 o 的
                // u0 离开后(必在 leftUnits, 上面已拒)或更小 o 的 u0
                // 再出现都是违背; 相等也是不严格递增。
                if fragment.u == 0 {
                    if let maxU0 = maxU0Ordinal, fragment.o <= maxU0 {
                        throw WorkerLookbackProjectionError.unitZeroOrdinalsNotIncreasing
                    }
                    maxU0Ordinal = fragment.o
                }
                // 次序约束 2: 同一序号的 u 严格递增 —— 同 o 更小或
                // 重复(离开后回来已被上面拒)的 u 都是违背。
                if let maxU = maxUOfOrdinal[fragment.o], fragment.u <= maxU {
                    throw WorkerLookbackProjectionError.unitNumbersRegressed
                }
                maxUOfOrdinal[fragment.o] = fragment.u
                currentUnit = key
                currentPrevI = fragment.i
            }
        }

        // 每组的完整单元：`0..<n` 齐全才拼成；不同 u 的片绝不混拼
        // （它们分属不同的 UnitKey，结构上就不可能混）。被区间两端
        // 截断的单元不齐全, 自然不参与显示 —— 但它们的存在合法。
        struct Unit {
            var o: UInt64
            var u: UInt64
            var k: String
            var completeContent: String?
        }
        var units: [Unit] = []
        units.reserveCapacity(groups.count)
        for (key, facts) in groups {
            guard let someFact = facts.values.first else { continue }
            let n = someFact.n
            var content = ""
            var complete = true
            for index in 0..<n {
                guard let fact = facts[index] else {
                    complete = false
                    break
                }
                content += fact.d
            }
            units.append(Unit(o: key.o, u: key.u, k: someFact.k,
                              completeContent: complete ? content : nil))
        }

        // 约束 4：每个完整工具单元的正文必须能解码为 WorkerTool
        // （含暂时不显示的旧版本 —— 非法数据没有「看不见就合法」）。
        for unit in units where unit.k == "tool" {
            if let content = unit.completeContent {
                guard let data = content.data(using: .utf8),
                      (try? JSONDecoder().decode(Wire.WorkerTool.self, from: data)) != nil
                else {
                    throw WorkerLookbackProjectionError.undecodableToolUnit
                }
            }
        }

        // 条目投影：按 o 升序；序号仅在单元 0 完整时才显示。
        var entries: [WorkerLookbackEntry] = []
        let ordinals = Set(units.map(\.o)).sorted()
        for ordinal in ordinals {
            let mine = units.filter { $0.o == ordinal }.sorted { $0.u < $1.u }
            guard let zero = mine.first(where: { $0.u == 0 }),
                  zero.completeContent != nil else {
                // 单元 0 尚缺片的序号：其片已存着，不显示。
                continue
            }
            let kind = kindOfOrdinal[ordinal] ?? zero.k
            switch kind {
            case "tool":
                // 显示 u 最大的完整单元：只到一部分片的新版本绝不顶掉
                // 已显示的旧完整版本，迟到的旧版本也不覆盖（它们本来
                // 就排在更小的 u 上，取最大的完整者天然正确）。
                guard let winner = mine.last(where: { $0.completeContent != nil }),
                      let content = winner.completeContent,
                      let data = content.data(using: .utf8),
                      let tool = try? JSONDecoder().decode(Wire.WorkerTool.self, from: data)
                else { continue }
                entries.append(WorkerLookbackEntry(
                    ordinal: ordinal, content: .tool(tool: tool)))
            case "text", "thinking":
                // 按 u = 0, 1, 2, ... 从 0 起连续拼接完整单元，遇到
                // 未齐或未加载的 u 即停。
                var text = ""
                var nextU: UInt64 = 0
                var contiguous = true
                while contiguous {
                    contiguous = false
                    for unit in mine where unit.u == nextU {
                        if let piece = unit.completeContent {
                            text += piece
                            nextU += 1
                            contiguous = true
                        }
                        break
                    }
                }
                entries.append(WorkerLookbackEntry(
                    ordinal: ordinal,
                    content: kind == "text" ? .text(text: text) : .thinking(text: text)))
            default:
                continue
            }
        }
        return entries
    }
}

// MARK: - 请求决策（纯函数）

/// 一次 `worker/activity` 请求的语义方向。`before == nil` 的尾部请求
/// 与向旧分页在落包后的尾补决策上行为不同：只有「从当前 end 读下的
/// 尾页」才有资格作为尾补链的第一页。
public enum WorkerLookbackDirection: Equatable, Sendable {
    /// 省略 `before` 的尾部读：首次回看、检查新写入、尾补链新回合、
    /// 以及 `INVALID_PARAMS` 之后从新 end 重读。
    case tail
    /// `before: lo` 的向更早读。
    case backward
    /// 尾补链续页：`before` 是上一页的 `b`。
    case fill
}

/// 请求决策的输入事实 —— 由合并机与在途/错误状态投影而来，纯数据。
public struct WorkerLookbackDecisionEnv: Equatable, Sendable {
    /// 已建立派生代（首个有效响应之后为 true，含空页 `[0, 0)`）。
    public var established: Bool
    /// 连续区间的 lo（未建立为 nil）。
    public var lo: UInt64?
    /// 连续区间的 hi（未建立为 nil）—— 尾部缺口判定需要它:
    /// `complete` 的任务也可能因尾补被打断而留有 `[hi, end)` 未读。
    public var hi: UInt64?
    /// 当前代的 end 事实。
    public var end: UInt64
    /// 当前代的 complete 事实。
    public var complete: Bool
    /// 有在途请求（单飞）。
    public var inFlight: Bool
    /// 有未清除的确定错误（重试前不自动再发）。
    public var hasError: Bool

    public init(established: Bool, lo: UInt64?, hi: UInt64? = nil,
                end: UInt64 = 0, complete: Bool,
                inFlight: Bool, hasError: Bool) {
        self.established = established
        self.lo = lo
        self.hi = hi
        self.end = end
        self.complete = complete
        self.inFlight = inFlight
        self.hasError = hasError
    }
}

public enum WorkerLookbackLogic {

    /// 「向更早读」的决策：用户上翻到顶部或点「查看更早的活动」/
    /// 「加载更早的活动」。返回应发的 `before`（nil 表示省略），
    /// 或 nil 表示这次意图发 0 次请求。规则（8 日方案 §4）：
    /// - 未读过：第一次请求省略 `before`；
    /// - 已有连续区间且 `lo > 0`：`before: lo`；
    /// - 当前代已读到开头（`lo == 0`）：向旧上翻 0 次请求；
    /// - 在途或出错状态：0 次（单飞；错误不自动重试）。
    public static func backwardDecision(
        _ env: WorkerLookbackDecisionEnv
    ) -> (before: UInt64?, direction: WorkerLookbackDirection)? {
        guard !env.inFlight, !env.hasError else { return nil }
        guard env.established else {
            return (before: nil, direction: .tail)
        }
        guard let lo = env.lo, lo > 0 else { return nil }
        return (before: lo, direction: .backward)
    }

    /// 用户尾部补齐入口的两种风味（复审: 终态尾补被打断后重开
    /// 必须有恢复入口）:
    /// - `checkNew`: `!complete` —— 来源还可能追加, 检查新写入;
    /// - `resumeGap`: `complete` 但 `hi < end` —— 任务已结束但尾部
    ///   缺口没补完(补链期间切页签/退后台作废旧在途的典型后果),
    ///   用户必须能重启补链, 否则 `[hi, end)` 永远无法补齐。
    public enum WorkerLookbackTailEntry: Equatable, Sendable {
        case checkNew
        case resumeGap
    }

    /// 尾部补齐入口的提供判定: 已建立、无错误, 且 (`!complete`
    /// 或 `hi < end`)。两个风味互斥 —— `!complete` 优先: 补链本身
    /// 就会连同新增长一起补到 hi, 一个入口足够。`complete` 且已读
    /// 满 `[0, end)` 后入口消失 —— 不把读完误报为还有得读。
    public static func tailEntryOffered(
        _ env: WorkerLookbackDecisionEnv
    ) -> WorkerLookbackTailEntry? {
        guard env.established, !env.hasError else { return nil }
        if !env.complete { return .checkNew }
        if (env.hi ?? 0) < env.end { return .resumeGap }
        return nil
    }

    /// 「检查新写入的活动」按钮的可见性: 尾部入口的 checkNew 风味。
    public static func checkNewOffered(_ env: WorkerLookbackDecisionEnv) -> Bool {
        tailEntryOffered(env) == .checkNew
    }

    /// 「检查新写入的活动」/「补齐剩余活动」共用的决策：显式点击
    /// 发一次省略 `before` 的尾部请求 —— 尾补链由落包逻辑重新展
    /// 开。在途、出错或条件不满足时 0 次。
    public static func tailFillDecision(
        _ env: WorkerLookbackDecisionEnv
    ) -> (before: UInt64?, direction: WorkerLookbackDirection)? {
        guard tailEntryOffered(env) != nil, !env.inFlight else { return nil }
        return (before: nil, direction: .tail)
    }

    /// 兼容别名: 「检查新写入」的决策就是尾部补齐决策。
    public static func checkNewDecision(
        _ env: WorkerLookbackDecisionEnv
    ) -> (before: UInt64?, direction: WorkerLookbackDirection)? {
        tailFillDecision(env)
    }

    /// 「重试」的决策：确定错误只由用户显式重试清除，绝不自动重试。
    /// 重发方向的自然下一发（按当前合并机状态，不是简单重放已废的
    /// 参数 —— 换代后旧 `before` 永远无效，盲目重放只会循环报错）：
    /// - `needsFreshTail`（INVALID_PARAMS、格式错误、投影非法或尾补
    ///   停滞 —— 重读同样的字节/游标只会重现同样的错误）：从新
    ///   `end` 尾部重读；
    /// - 失败方向是向旧/首次：按 `backwardDecision` 的自然规则
    ///   （忽略错误闩锁本身）；
    /// - 失败方向是检查新写入或尾补：从新 `end` 尾部重读，尾补链
    ///   由落包逻辑重新展开。
    public static func retryDecision(
        failedDirection: WorkerLookbackDirection,
        needsFreshTail: Bool,
        env: WorkerLookbackDecisionEnv
    ) -> (before: UInt64?, direction: WorkerLookbackDirection)? {
        guard !env.inFlight else { return nil }
        if needsFreshTail {
            return (before: nil, direction: .tail)
        }
        switch failedDirection {
        case .backward:
            guard env.established else {
                return (before: nil, direction: .tail)
            }
            guard let lo = env.lo, lo > 0 else { return nil }
            return (before: lo, direction: .backward)
        case .tail, .fill:
            return (before: nil, direction: .tail)
        }
    }

    /// 落包后的尾补续发决策（设计 §6：`end` 大于 hi 时，从 `end`
    /// 往前取到某页 `b ≤ hi` 为止；跨 hi 的行按位置去重，不重不漏）。
    /// 2026-12 复审修订的两条边界:
    /// - **链的语义是补 `[hi, end)`**：续链只在「还没接上合并前的
    ///   `previousHi`」时才有意义 (`response.b > previousHi`)。一旦
    ///   本页接上 (`response.b <= previousHi`), 合并级联后 `hi` 抵达
    ///   本链右端; 若此时 `end` 仍大于 `hi`, 说明读取期间尾部又有了
    ///   新增长 —— 继续往旧翻只会远离缺口, 必须 `.freshTail` 从最新
    ///   `end` 重新展开。`.backward` 页发现 `end > hi` 同理: 向旧翻
    ///   的职责是向旧, 尾部缺口永远交给 `.freshTail`。
    /// - **`b == 0` 按方向区分**: `.backward` 读到文件头是完全正常
    ///   的「向旧到底」, 尾部缺口照旧 `.freshTail`; 只有 `.tail`/
    ///   `.fill` 的尾补链到 `b == 0` 仍未接上 `previousHi`（也就是
    ///   服务器违背了「合法请求只要没到开头就至少返回一行, 分页总
    ///   能前进」）才是 `.stuck`。`.stuck` 必须配合
    ///   `failureNeedsFreshTail = true`, 重试从新尾恢复。
    public enum FillContinuation: Equatable, Sendable {
        case none
        case `continue`(before: UInt64)
        case freshTail
        case stuck
    }

    /// - Parameters:
    ///   - response/end/hi: 合并后的合并机 `end` 与 `hi` 以及本页回包。
    ///   - previousHi: 合并**前**的 `hi`（未建立为 nil）——链的合拢
    ///     判定只认它: 本链页面间互接造成的中途 `hi` 增长不算合拢。
    ///   - generationReplaced: 本页触发了换代 —— 旧链的语境整段作废,
    ///     `previousHi` 对新代无意义。
    public static func fillContinuation(
        response: Wire.WorkerActivityResult,
        direction: WorkerLookbackDirection,
        beforeSent: UInt64?,
        end: UInt64, hi: UInt64?,
        previousHi: UInt64?,
        generationReplaced: Bool
    ) -> FillContinuation {
        guard let hi, end > hi else { return .none }
        // 换代页(复审: 换代时尾补方向): 新代的尾部缺口 `[hi, end)`
        // 只能 `.freshTail` 从最新 end 往前补 —— 顺着旧 `.fill` 链
        // 再读一页只会走向新代的旧端, 永远补不上缺口。本页自身已
        // 并入的部分不浪费: 合并已完成, 补尾与它位置去重。
        if generationReplaced { return .freshTail }
        // 链的合拢判定基准: 换代后合并前的 hi 属于旧代, 不作数
        // (上面已返回, 这里 joinHi 必为 previousHi 本身)。
        let joinHi = previousHi
        switch direction {
        case .backward:
            // 向旧页的迟到回包或 b == 0 的到底页显示 end 增长: 补尾
            // 永远从最新 end 重新展开, 与向旧翻的正文无关。
            return .freshTail
        case .tail:
            // 尾页 (校验已保证 e == end): 若未接上 previousHi, 它就是
            // 链头, 续链 before: 本页 b。
            if let joinHi, response.b <= joinHi {
                // 已合拢却仍 end > hi: 读取期间尾部新增长 —— 补新缺口。
                return .freshTail
            }
            if response.b == 0 {
                // 链头同时到了文件头: 没有 previousHi 可接时这不异常
                // (首次尾读 hi == end 已在守卫里返回); 有而未接上
                // 即服务器契约违背。
                return joinHi == nil ? .freshTail : .stuck
            }
            return .continue(before: response.b)
        case .fill:
            if let joinHi, response.b <= joinHi {
                // 本链接上旧区间: 合并后 hi 抵达链右端。end 仍大于
                // hi ⇔ 读取期间尾部又有新增长 —— 旧链职责已尽, 新
                // 缺口只能 `.freshTail`, 绝不继续往旧端翻。
                return .freshTail
            }
            if response.b == 0 {
                // 到文件头仍未合拢: 服务器契约违背 —— 除非换代使
                // previousHi 失效(新语境重新展开)。
                return joinHi == nil ? .freshTail : .stuck
            }
            return .continue(before: response.b)
        }
    }
}

// MARK: - 滚动意图归并（纯状态机）

/// 活动回看「上翻到顶部触发向旧读」的意图归并机（原方案 §4 意图
/// 判定的回看实例）。纯值类型, 事件只有四类 —— 没有输入就没有输出:
/// 首次打开、切页签、纯布局变化、停手后都是 0 次。
///
/// 语义:
/// - 用户朝旧端真实拖动越过阈值时记一次**本手势**的意图: 已在顶部
///   附近立即触发一次; 尚远离顶部则挂起 —— 抬手后靠惯性(或继续拖
///   动)使内容进入顶部一屏内时触发这一次并消费;
/// - 一次连续手势最多触发一次: 触发后本手势内不再挂起新意图;
/// - 滚动真正停稳（不在拖动也不在惯性）或新的内容布局变化到来时,
///   未消费的旧意图清除 —— 停手即失效, 布局噪音绝不留存 intent;
/// - VoiceOver 的触发不走此机(它是离散动作, 由视图按位置直接判定)。
public struct WorkerLookbackScrollTrigger: Equatable, Sendable {

    public enum Decision: Equatable, Sendable {
        /// 触发一次向更早读的用户意图。
        case fire
        case none
    }

    /// 当前是否处于一次连续手势中（onChanged 首次到来到 onEnded）。
    private var dragging = false
    /// 本手势已经触发过一次 —— 不再挂起也不再触发。
    private var firedThisGesture = false
    /// 本手势挂起、等待进入顶部时消费的意图。
    private var pending = false

    public init() {}

    /// 用户朝旧端拖动越过阈值（`translation.height > 24` 之后上报,
    /// 一次手势内可能多次 —— 机器内部幂等）。
    public mutating func draggedTowardOlder(nearTop: Bool) -> Decision {
        if !dragging {
            // 新手势开始: 状态归位。
            dragging = true
            firedThisGesture = false
            pending = false
        }
        guard !firedThisGesture else { return .none }
        if nearTop {
            firedThisGesture = true
            pending = false
            return .fire
        }
        pending = true
        return .none
    }

    /// 手势抬手: 挂起的意图保留给惯性 —— 它只属于这一次手势的
    /// 运动链, 停稳或布局变化时才消亡。
    public mutating func dragEnded() {
        dragging = false
    }

    /// 内容进入顶部一屏内（nearTop 由 false 变 true 的沿）：消费
    /// 挂起的意图 —— 但**只在内容偏移确实朝旧端移动过时触发**
    /// (`movingTowardOlder`: 视图记录上次偏移, `offset` 严格变小
    /// 才算)。惯性期间仅因视口高度扩大(旋转/改尺寸)使 nearTop
    /// 变真而偏移未降, 是布局事件不是浏览意图: 意图就此消费作
    /// 废 —— 它既不能误触发, 也不再留到以后触发。
    public mutating func nearTopEntered(movingTowardOlder: Bool) -> Decision {
        guard pending else { return .none }
        pending = false
        firedThisGesture = true
        return movingTowardOlder ? .fire : .none
    }

    /// 滚动真正停稳（不拖动、不惯性）：未消费的旧意图清除 ——
    /// 停手即失效。
    public mutating func scrollSettled() {
        pending = false
    }

    /// 新的内容布局变化（前插、原位增长、段展开等）：未消费的
    /// 旧意图清除 —— 布局噪音绝不替用户消费意图。
    public mutating func contentLayoutChanged() {
        pending = false
    }

    /// 视口高度变化（旋转、分屏、页头横条出现/消失）：未消费的
    /// 惯性意图立即作废 (终审): 「进入顶部一屏内」的阈值随视口高
    /// 度改变, 旧阈值下挂起的意图在新阈值下不再等价于用户的浏
    /// 览意图 —— 例如偏移从峰值 700 降到 650 仍在一屏外, 视口扩
    /// 大到 720 后偏移不变却「进入」了顶部: 那不是滚动, 是布局。
    public mutating func viewportResized() {
        pending = false
    }
}

// MARK: - 诚实标注

/// 回看段的标注项（8 日方案 §4 如实标注）。纯枚举使每一个分支都可
/// 直接单测；文案拼装是唯一的消费处。
public enum WorkerLookbackNote: Hashable, Sendable {
    /// 「已读到 <readThrough 格式化时间>」。
    case readThrough(UInt64)
    /// 「由已存消息投影，不含运行时提示」。
    case projectedFromStoredMessages
    /// sourceMissing && neverStarted。
    case neverStartedNoRecords
    /// sourceMissing && !neverStarted。
    case recordsNotFound
    /// 非 missing、`sourceLen == 0` 且暂无可显示条目: 来源文件
    /// 本身就是空的 —— 与「有记录但暂不可投影」是两种真实空态。
    case emptySourceFile
    /// 非 missing、`sourceLen > 0` 或未知, 且暂无可显示条目（且
    /// 没有出错 —— 出错时读到的事实不作空缺证据）。
    case nothingDisplayable
    /// eventsTruncated && sourceGap == .skippedLines。
    case skippedLinesGap
    /// eventsTruncated && sourceGap == .stoppedSaving。
    case stoppedSavingGap
    /// trailingPartial == true：末尾残行未投影。
    case trailingPartialLine
    /// complete 且已读完 `[0, end)`。
    case reachedEarliestAndEnded
}

/// 标注的输入事实（合并机状态 + 当前投影出的条目数 + 错误事实）。
public struct WorkerLookbackNoteEnv: Equatable, Sendable {
    public var readThrough: UInt64
    public var complete: Bool
    public var lo: UInt64?
    public var hi: UInt64?
    public var end: UInt64
    public var sourceMissing: Bool
    public var neverStarted: Bool
    public var sourceLen: UInt64?
    public var trailingPartial: Bool
    public var eventsTruncated: Bool
    public var sourceGap: Wire.WorkerSourceGap?
    /// 当前投影出的条目数（未建立时为 0）。
    public var entryCount: Int
    /// 有未清除的确定错误 —— 出错时已读内容保留, 但「暂无可显示」
    /// 的空缺结论不能再按条目数下（错误本身才是真相）。
    public var hasError: Bool

    public init(readThrough: UInt64, complete: Bool, lo: UInt64?, hi: UInt64?,
                end: UInt64, sourceMissing: Bool, neverStarted: Bool,
                sourceLen: UInt64?, trailingPartial: Bool, eventsTruncated: Bool,
                sourceGap: Wire.WorkerSourceGap?, entryCount: Int, hasError: Bool) {
        self.readThrough = readThrough
        self.complete = complete
        self.lo = lo
        self.hi = hi
        self.end = end
        self.sourceMissing = sourceMissing
        self.neverStarted = neverStarted
        self.sourceLen = sourceLen
        self.trailingPartial = trailingPartial
        self.eventsTruncated = eventsTruncated
        self.sourceGap = sourceGap
        self.entryCount = entryCount
        self.hasError = hasError
    }
}

public enum WorkerLookbackNotes {

    /// 回看段的完整标注序列（按显示顺序）。只在已建立派生代后调用。
    public static func notes(_ env: WorkerLookbackNoteEnv) -> [WorkerLookbackNote] {
        var out: [WorkerLookbackNote] = [
            .readThrough(env.readThrough),
            .projectedFromStoredMessages,
        ]
        if env.sourceMissing {
            if env.neverStarted {
                out.append(.neverStartedNoRecords)
            } else {
                out.append(.recordsNotFound)
            }
        } else if env.entryCount == 0, !env.hasError {
            // 非 missing、无条目且没有出错 —— 两种真实空态分开说
            // (终审): sourceLen == 0 是「来源本身就是空文件」;
            // sourceLen > 0 或未知是「有记录但暂无可投影的条目」。
            // 出错时条目数是失败现场的残留, 不作空缺证据 —— 错误
            // 本身已经在操作行显示。
            if env.sourceLen == 0 {
                out.append(.emptySourceFile)
            } else {
                out.append(.nothingDisplayable)
            }
        }
        if env.eventsTruncated {
            switch env.sourceGap {
            case .skippedLines:
                out.append(.skippedLinesGap)
            case .stoppedSaving:
                out.append(.stoppedSavingGap)
            case nil:
                // 协议不变量是 eventsTruncated ⇒ sourceGap 非空；一个
                // 违反它的响应没有任何可证明的缺口形状可写 —— 宁可
                // 不写，绝不编造停止位置或缺口形状。
                break
            }
        }
        if env.trailingPartial {
            out.append(.trailingPartialLine)
        }
        // complete 且已读完 [0, end)：已读到最早且来源已结束。
        if env.complete, let lo = env.lo, let hi = env.hi, lo == 0, hi >= env.end {
            out.append(.reachedEarliestAndEnded)
        }
        return out
    }

    /// 标注文案（唯一拼装处）。readThrough 是毫秒 epoch。
    public static func render(_ note: WorkerLookbackNote) -> String {
        switch note {
        case let .readThrough(ms):
            return "已读到 \(formatEpochMs(ms))"
        case .projectedFromStoredMessages:
            return "由已存消息投影，不含运行时提示"
        case .neverStartedNoRecords:
            return "任务没有启动过，没有早期活动可回看"
        case .recordsNotFound:
            return "没有找到可回看的记录"
        case .emptySourceFile:
            return "来源记录为空（0 字节）"
        case .nothingDisplayable:
            return "有记录，但暂无可显示的早期活动"
        case .skippedLinesGap:
            return "后端日志跳过了 8 MiB 预算内放不下的行，之后较小的行仍可能写入；缺口位置未知，回看可能缺文字或条目，工具状态可能停在旧值"
        case .stoppedSavingGap:
            return "后端在某处停止保存（超出 8 MiB 合计预算或写入失败），此后的记录没有存下"
        case .trailingPartialLine:
            return "末尾存在未写完的残行，未予投影"
        case .reachedEarliestAndEnded:
            return "已读到最早，来源已结束"
        }
    }

    /// 毫秒 epoch 的本地格式化（与详情页的时间格式一致）。
    public static func formatEpochMs(_ ms: UInt64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(ms) / 1000)
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "zh-Hans")
        formatter.dateFormat = "M月d日 HH:mm"
        return formatter.string(from: date)
    }
}
