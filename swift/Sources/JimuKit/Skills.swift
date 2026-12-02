import CJimu
import Darwin
import Dispatch
import Foundation

/// Pure-FFI skill discovery returning parsed descriptors, content revisions, and XML prompt block.
public struct JimuSkillDiscovery: Sendable {
    public struct Configuration: Encodable, Sendable {
        public struct Rule: Encodable, Sendable {
            public enum Selector: Encodable, Sendable {
                case byName(String)
                case byPath(URL)

                private enum CodingKeys: String, CodingKey {
                    case byName = "by_name"
                    case byPath = "by_path"
                }

                public func encode(to encoder: any Encoder) throws {
                    var container = encoder.container(keyedBy: CodingKeys.self)
                    switch self {
                    case .byName(let name): try container.encode(name, forKey: .byName)
                    case .byPath(let path): try container.encode(path.path, forKey: .byPath)
                    }
                }
            }

            public var selector: Selector
            public var enabled: Bool

            public init(_ selector: Selector, enabled: Bool) {
                self.selector = selector
                self.enabled = enabled
            }
        }

        public var cwd: URL?
        public var walkBoundary: JimuWalkBoundary
        public var projectRootMarkers: [String]
        public var projectSkillDirs: [String]
        public var includeAgentsSkills: Bool
        public var includeUserSkills: Bool
        public var userSkillDirs: [String]
        public var homeDirOverride: URL?
        public var extraRoots: [URL]
        public var bundledRoots: [URL]
        public var rules: [Rule]

        public init(
            cwd: URL? = nil,
            walkBoundary: JimuWalkBoundary = .projectRoot,
            projectRootMarkers: [String] = [".git"],
            projectSkillDirs: [String] = [],
            includeAgentsSkills: Bool = true,
            includeUserSkills: Bool = true,
            userSkillDirs: [String] = [],
            homeDirOverride: URL? = nil,
            extraRoots: [URL] = [],
            bundledRoots: [URL] = [],
            rules: [Rule] = []
        ) {
            self.cwd = cwd
            self.walkBoundary = walkBoundary
            self.projectRootMarkers = projectRootMarkers
            self.projectSkillDirs = projectSkillDirs
            self.includeAgentsSkills = includeAgentsSkills
            self.includeUserSkills = includeUserSkills
            self.userSkillDirs = userSkillDirs
            self.homeDirOverride = homeDirOverride
            self.extraRoots = extraRoots
            self.bundledRoots = bundledRoots
            self.rules = rules
        }

        private enum CodingKeys: String, CodingKey {
            case cwd, rules
            case walkBoundary = "walk_boundary"
            case projectRootMarkers = "project_root_markers"
            case projectSkillDirs = "project_skill_dirs"
            case includeAgentsSkills = "include_agents_skills"
            case includeUserSkills = "include_user_skills"
            case userSkillDirs = "user_skill_dirs"
            case homeDirOverride = "home_dir_override"
            case extraRoots = "extra_roots"
            case bundledRoots = "bundled_roots"
        }

        public func encode(to encoder: any Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            try container.encodeIfPresent(cwd?.path, forKey: .cwd)
            try container.encode(walkBoundary, forKey: .walkBoundary)
            try container.encode(projectRootMarkers, forKey: .projectRootMarkers)
            try container.encode(projectSkillDirs, forKey: .projectSkillDirs)
            try container.encode(includeAgentsSkills, forKey: .includeAgentsSkills)
            try container.encode(includeUserSkills, forKey: .includeUserSkills)
            try container.encode(userSkillDirs, forKey: .userSkillDirs)
            try container.encodeIfPresent(homeDirOverride?.path, forKey: .homeDirOverride)
            try container.encode(extraRoots.map(\.path), forKey: .extraRoots)
            try container.encode(bundledRoots.map(\.path), forKey: .bundledRoots)
            try container.encode(rules, forKey: .rules)
        }
    }

    public struct Entry: Sendable, Equatable {
        public let name: String
        public let description: String
        public let location: URL
        public let disableModelInvocation: Bool
        public let revision: String

        public init(
            name: String,
            description: String,
            location: URL,
            disableModelInvocation: Bool,
            revision: String
        ) {
            self.name = name
            self.description = description
            self.location = location
            self.disableModelInvocation = disableModelInvocation
            self.revision = revision
        }
    }

    public struct Catalog: Sendable, Equatable {
        public let skills: [Entry]
        public let prompt: String

        public init(skills: [Entry], prompt: String) {
            self.skills = skills
            self.prompt = prompt
        }
    }

    private struct WireEntry: Decodable {
        let name: String
        let description: String
        let location: String
        let disableModelInvocation: Bool
        let revision: String

        enum CodingKeys: String, CodingKey {
            case name
            case description
            case location
            case disableModelInvocation = "disable_model_invocation"
            case revision
        }
    }

    private struct WireResponse: Decodable {
        let skills: [WireEntry]
        let prompt: String
    }

    public static func discover(roots: [URL]) throws -> Catalog {
        try discover(json: encodeJSONString(roots.map(\.path)), using: jimu_discover_skills)
    }

    public static func discover(config: Configuration) throws -> Catalog {
        try discover(json: encodeJSONString(config), using: jimu_discover_skills_with_config)
    }

    /// Resolves canonical watch directories using Rust `jimu_kit::collect_skill_watch_dirs`.
    public static func watchDirectories(config: Configuration) throws -> [URL] {
        let json = try encodeJSONString(config)
        var errorPtr: UnsafeMutablePointer<CChar>?
        let rawPtr = json.withCString { jimu_collect_skill_watch_dirs($0, &errorPtr) }
        guard let jsonStr = takeOwnedCString(rawPtr) else {
            let message = takeOwnedCString(errorPtr) ?? "Failed to collect skill watch directories"
            throw JimuError.io(message)
        }
        guard let data = jsonStr.data(using: .utf8) else {
            throw JimuError.internalError("Invalid UTF-8 returned by jimu_collect_skill_watch_dirs")
        }
        let paths = try JSONDecoder().decode([String].self, from: data)
        return paths.map { URL(fileURLWithPath: $0, isDirectory: true) }
    }

    private static func discover(
        json: String,
        using discover: (UnsafePointer<CChar>?, UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?) -> UnsafeMutablePointer<CChar>?
    ) throws -> Catalog {
        var errorPtr: UnsafeMutablePointer<CChar>?
        let rawPtr = json.withCString { discover($0, &errorPtr) }
        guard let jsonStr = takeOwnedCString(rawPtr) else {
            let message = takeOwnedCString(errorPtr) ?? "Failed to discover skills"
            throw JimuError.io(message)
        }
        guard let data = jsonStr.data(using: .utf8) else {
            throw JimuError.internalError("Invalid UTF-8 returned by jimu_discover_skills")
        }
        let decoded = try JSONDecoder().decode(WireResponse.self, from: data)
        let entries = decoded.skills.map { wire in
            Entry(
                name: wire.name,
                description: wire.description,
                location: URL(fileURLWithPath: wire.location),
                disableModelInvocation: wire.disableModelInvocation,
                revision: wire.revision
            )
        }
        return Catalog(skills: entries, prompt: decoded.prompt)
    }
}

/// Event-driven skill directory watcher backed by `DispatchSource.makeFileSystemObjectSource` (`O_EVTONLY`, zero polling).
public actor JimuSkillCatalog {
    public let roots: [URL]
    public let config: JimuSkillDiscovery.Configuration
    public nonisolated let updates: AsyncStream<Void>

    private let watcher: WatcherBox

    public init(roots: [URL]) {
        let config = JimuSkillDiscovery.Configuration(
            includeAgentsSkills: false,
            includeUserSkills: false,
            extraRoots: roots
        )
        self.init(config: config)
    }

    public init(config: JimuSkillDiscovery.Configuration) {
        self.roots = config.extraRoots
        self.config = config
        var capturedContinuation: AsyncStream<Void>.Continuation?
        self.updates = AsyncStream<Void>(bufferingPolicy: .bufferingNewest(1)) { continuation in
            capturedContinuation = continuation
        }
        self.watcher = WatcherBox(config: config, continuation: capturedContinuation!)
        self.watcher.start()
    }

    deinit {
        watcher.close()
    }

    /// Runs skill discovery for `config` and refreshes watched directories from Rust.
    public func discover() throws -> JimuSkillDiscovery.Catalog {
        watcher.resync()
        return try JimuSkillDiscovery.discover(config: config)
    }

    /// Cancels all file system event sources and finishes the `updates` stream.
    public func close() {
        watcher.close()
    }

    private final class WatcherBox: @unchecked Sendable {
        private let config: JimuSkillDiscovery.Configuration
        private let continuation: AsyncStream<Void>.Continuation
        private let queue = DispatchQueue(label: "jimu.skills.watcher")
        private let lock = NSLock()
        private var sources: [String: DispatchSourceFileSystemObject] = [:]
        private var closed = false

        init(config: JimuSkillDiscovery.Configuration, continuation: AsyncStream<Void>.Continuation) {
            self.config = config
            self.continuation = continuation
        }

        func start() {
            lock.withLock {
                guard !closed else { return }
                syncSourcesLocked()
            }
        }

        func resync() {
            lock.withLock {
                guard !closed else { return }
                syncSourcesLocked()
            }
        }

        func close() {
            let toCancel: [DispatchSourceFileSystemObject] = lock.withLock {
                guard !closed else { return [] }
                closed = true
                let list = Array(sources.values)
                sources.removeAll()
                return list
            }
            for source in toCancel {
                source.cancel()
            }
            continuation.finish()
        }

        private func handleEvent(for path: String, flags: DispatchSource.FileSystemEvent) {
            let shouldYield = lock.withLock { () -> Bool in
                guard !closed else { return false }
                if flags.contains(.delete) || flags.contains(.rename) {
                    if let stale = sources.removeValue(forKey: path) {
                        stale.cancel()
                    }
                }
                syncSourcesLocked()
                return true
            }
            if shouldYield {
                continuation.yield(())
            }
        }

        private func syncSourcesLocked() {
            let desiredPaths = collectWatchTargets()

            for (path, source) in sources where !desiredPaths.contains(path) {
                sources.removeValue(forKey: path)
                source.cancel()
            }

            for path in desiredPaths where sources[path] == nil {
                guard let source = makeSource(for: path) else { continue }
                sources[path] = source
                source.resume()
            }
        }

        private func collectWatchTargets() -> Set<String> {
            let dirs = (try? JimuSkillDiscovery.watchDirectories(config: config)) ?? []
            let fm = FileManager.default
            var targets: Set<String> = []
            for dir in dirs {
                let dirPath = dir.path
                targets.insert(dirPath)
                let skillPath = dir.appendingPathComponent("SKILL.md").path
                var isDir: ObjCBool = false
                if fm.fileExists(atPath: skillPath, isDirectory: &isDir), !isDir.boolValue {
                    targets.insert(skillPath)
                }
            }
            return targets
        }

        private func makeSource(for path: String) -> DispatchSourceFileSystemObject? {
            let fd = Darwin.open(path, O_EVTONLY)
            guard fd >= 0 else { return nil }

            let source = DispatchSource.makeFileSystemObjectSource(
                fileDescriptor: fd,
                eventMask: [.write, .rename, .delete, .attrib],
                queue: queue
            )
            source.setEventHandler { [weak self, weak source] in
                guard let self else { return }
                let flags = source?.data ?? []
                self.handleEvent(for: path, flags: flags)
            }
            source.setCancelHandler {
                Darwin.close(fd)
            }
            return source
        }
    }
}
