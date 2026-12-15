// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface IFrameRecoveryAccount {
    function recoveryModule() external view returns (address);
    function recoveryEpoch() external view returns (uint256);
    function approvalCommitment() external view returns (bytes32);
    function frozen() external view returns (bool);
    function freezeUntil() external view returns (uint96);
    function freeze() external;
    function noticeRecovery(bytes32 proposal, uint96 readyAt) external;
    function recover(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 proposal
    ) external;
}

interface IFrameRecoveryPolicy is IFrameRecoveryAccount {
    function requiresSpendingKey() external view returns (bool);
    function protectionDelay() external view returns (uint48);
}

/// @notice A guardian votes with an ordinary transaction from its own account.
/// Recovery replaces the owner and any configured approval key. It cannot submit calls or spend account funds.
contract PaliFrameRecovery {
    IFrameRecoveryPolicy public immutable account;
    uint256 public immutable threshold;
    uint48 public immutable delay;
    uint48 public immutable window;
    mapping(address => bool) private members;

    struct Proposal {
        // Each distinct nonzero guardian address has at most one vote.
        uint160 votes;
        uint96 readyAt;
        mapping(address => bool) approved;
    }

    mapping(bytes32 => Proposal) private proposals;
    // A restored wallet can rediscover its one-of-one guardian without an
    // event archive. Keep the identity out of the shared runtime bytecode.
    address public singleGuardian;

    // The latest threshold vote must be reviewable after a wallet restore.
    // Its hash, epoch, ready time and policy parameters already exist elsewhere.
    struct Request {
        bytes32 owner;
        bytes32 approver;
        bytes32 salt;
        uint64 ownerRotation;
        uint64 approvalRotation;
    }
    Request private current;
    mapping(uint256 => Proposal) private freezes;

    event Voted(bytes32 indexed proposal, address indexed guardian, bytes32 indexed commitment, uint256 epoch);
    event Ready(bytes32 indexed proposal, uint256 readyAt);
    event Recovered(bytes32 indexed proposal, bytes32 indexed commitment);

    error InvalidConfiguration();
    error InactivePolicy();
    error AlreadyVoted();
    error NotGuardian();
    error OutsideRecoveryWindow();

    constructor(address account_, address[] memory guardians, uint256 threshold_, uint48 delay_, uint48 window_) {
        if (account_ == address(0) || threshold_ == 0 || threshold_ > guardians.length || delay_ == 0 || window_ == 0) {
            revert InvalidConfiguration();
        }
        account = IFrameRecoveryPolicy(account_);
        threshold = threshold_;
        delay = delay_;
        window = window_;
        for (uint256 i; i < guardians.length; ++i) {
            address guardian = guardians[i];
            if (guardian == address(0) || guardian == account_ || members[guardian]) revert InvalidConfiguration();
            if (guardians.length == 1) singleGuardian = guardian;
            else members[guardian] = true;
        }
    }

    function isGuardian(address guardian) public view returns (bool) {
        address sole = singleGuardian;
        return sole == address(0) ? members[guardian] : guardian == sole;
    }

    modifier onlyGuardian() {
        if (!isGuardian(msg.sender)) revert NotGuardian();
        _;
    }

    function freeze(uint256 epoch) external onlyGuardian {
        if (!installed(epoch) || _approvalCommitment() == 0 || _freezeUntil() != 0) revert InactivePolicy();
        if (addVote(freezes[epoch])) account.freeze();
    }

    function addVote(Proposal storage p) private returns (bool) {
        uint256 quorum = threshold;
        if (p.votes >= quorum) revert AlreadyVoted();
        // A sole guardian is already identified by the vote count.
        if (singleGuardian == address(0)) {
            if (p.approved[msg.sender]) revert AlreadyVoted();
            p.approved[msg.sender] = true;
        }
        return ++p.votes == quorum;
    }

    function proposalId(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 salt
    ) public view returns (bytes32) {
        return keccak256(
            abi.encode(
                block.chainid,
                address(this),
                address(account),
                nextCommitment,
                newRotation,
                nextApproval,
                approvalRotation,
                epoch,
                salt
            )
        );
    }

    function status(bytes32 proposal) external view returns (uint256 votes, uint256 readyAt) {
        Proposal storage p = proposals[proposal];
        return (p.votes, p.readyAt);
    }

    function currentRequest() external view returns (
        bytes32 nextCommitment, uint64 newRotation, bytes32 nextApproval, uint64 approvalRotation, bytes32 salt
    ) {
        (, bytes32 id,,) = recoveryState();
        if (id == 0) return (0, 0, 0, 0, 0);
        Request storage r = current;
        return (r.owner, r.ownerRotation, r.approver, r.approvalRotation, r.salt);
    }

    // Recomputing the ID in the active epoch hides stale terms without a second epoch slot.
    function pending(uint256 epoch) private view returns (bytes32 id, uint96 readyAt, uint96 expiresAt) {
        Request storage r = current;
        if (r.owner == 0) return (0, 0, 0);
        id = proposalId(r.owner, r.ownerRotation, r.approver, r.approvalRotation, epoch, r.salt);
        readyAt = proposals[id].readyAt;
        if (readyAt == 0) return (0, 0, 0);
        expiresAt = readyAt + _window();
    }

    function recoveryState() public view returns (uint256 epoch, bytes32 proposal, uint96 readyAt, uint96 expiresAt) {
        if (_recoveryModule() != address(this)) return (0, 0, 0, 0);
        epoch = _recoveryEpoch();
        (proposal, readyAt, expiresAt) = pending(epoch);
    }

    function decisionAllowed(uint256 epoch, bytes32 id, uint96 opensAt, bool approve) external view returns (bool) {
        if (!installed(epoch)) return false;
        (bytes32 proposal, uint96 readyAt, uint96 expiresAt) = pending(epoch);
        if (id != proposal) return false;
        if (id == 0) return !approve && block.timestamp < opensAt && opensAt == _freezeUntil();
        if (opensAt != readyAt) return false;
        return !approve || (_requiresSpendingKey() && block.timestamp >= readyAt && block.timestamp < expiresAt);
    }

    function vote(
        bytes32 nextCommitment,
        uint64 newRotation,
        bytes32 nextApproval,
        uint64 approvalRotation,
        uint256 epoch,
        bytes32 salt
    ) external onlyGuardian {
        if (!installed(epoch)) revert InactivePolicy();
        if (
            nextCommitment == bytes32(0) || newRotation == type(uint64).max || nextCommitment == nextApproval
                || approvalRotation == type(uint64).max || (nextApproval == bytes32(0) && approvalRotation != 0)
                || (nextApproval == bytes32(0)) != (_approvalCommitment() == bytes32(0))
        ) revert InvalidConfiguration();
        bytes32 id = proposalId(nextCommitment, newRotation, nextApproval, approvalRotation, epoch, salt);
        Proposal storage p = proposals[id];
        bool reached = addVote(p);
        emit Voted(id, msg.sender, nextCommitment, epoch);
        if (reached) {
            (,, uint96 priorExpiry) = pending(epoch);
            if (block.timestamp < priorExpiry) revert OutsideRecoveryWindow();
            uint256 readyAt = block.timestamp + account.protectionDelay() + delay;
            if (readyAt + _window() > type(uint96).max) revert OutsideRecoveryWindow();
            current = Request(nextCommitment, nextApproval, salt, newRotation, approvalRotation);
            p.readyAt = uint96(readyAt);
            account.noticeRecovery(id, p.readyAt);
            emit Ready(id, p.readyAt);
        }
    }

    /// @notice Required approval and installation happen in the same authenticated account call.
    function execute(bytes32 proposal) external {
        if (_recoveryModule() != address(this) || (_requiresSpendingKey() && msg.sender != address(account))) {
            revert InactivePolicy();
        }
        uint256 epoch = _recoveryEpoch();
        (bytes32 id, uint96 readyAt, uint96 expiresAt) = pending(epoch);
        if (id == 0 || id != proposal || block.timestamp < readyAt || block.timestamp >= expiresAt) {
            revert OutsideRecoveryWindow();
        }
        Request storage r = current;
        account.recover(r.owner, r.ownerRotation, r.approver, r.approvalRotation, epoch, id);
        emit Recovered(id, r.owner);
    }

    function installed(uint256 epoch) private view returns (bool) {
        return _recoveryModule() == address(this) && _recoveryEpoch() == epoch;
    }

    // These shared typed reads keep solc from embedding a separate immutable
    // and ABI decoding sequence at each call site in every user's module.
    function _window() private view returns (uint96) { return window; }
    function _recoveryEpoch() private view returns (uint256) { return account.recoveryEpoch(); }
    function _recoveryModule() private view returns (address) { return account.recoveryModule(); }
    function _requiresSpendingKey() private view returns (bool) { return account.requiresSpendingKey(); }
    function _approvalCommitment() private view returns (bytes32) { return account.approvalCommitment(); }
    function _freezeUntil() private view returns (uint96) { return account.freezeUntil(); }
}
