// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface IFrameRecoveryAccount {
    function recoveryModule() external view returns (address);
    function recoveryEpoch() external view returns (uint256);
    function recover(bytes32 nextCommitment, uint64 newRotation, uint256 epoch) external;
}

/// @notice A guardian votes with an ordinary transaction from its own account.
/// Recovery replaces the owner commitment. It cannot submit calls or spend account funds.
contract PaliFrameRecovery {
    IFrameRecoveryAccount public immutable account;
    uint256 public immutable threshold;
    uint48 public immutable delay;
    uint48 public immutable window;
    mapping(address => bool) public isGuardian;

    struct Proposal {
        uint256 votes;
        uint256 readyAt;
        mapping(address => bool) approved;
    }

    mapping(bytes32 => Proposal) private proposals;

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
        account = IFrameRecoveryAccount(account_);
        threshold = threshold_;
        delay = delay_;
        window = window_;
        for (uint256 i; i < guardians.length; ++i) {
            address guardian = guardians[i];
            if (guardian == address(0) || guardian == account_ || isGuardian[guardian]) revert InvalidConfiguration();
            isGuardian[guardian] = true;
        }
    }

    function proposalId(bytes32 nextCommitment, uint64 newRotation, uint256 epoch, bytes32 salt)
        public
        view
        returns (bytes32)
    {
        return keccak256(
            abi.encode(block.chainid, address(this), address(account), epoch, nextCommitment, newRotation, salt)
        );
    }

    function status(bytes32 proposal) external view returns (uint256 votes, uint256 readyAt) {
        Proposal storage p = proposals[proposal];
        return (p.votes, p.readyAt);
    }

    function vote(bytes32 nextCommitment, uint64 newRotation, uint256 epoch, bytes32 salt) external {
        if (!isGuardian[msg.sender]) revert NotGuardian();
        if (nextCommitment == bytes32(0) || newRotation == type(uint64).max) revert InvalidConfiguration();
        ensureInstalled(epoch);
        bytes32 id = proposalId(nextCommitment, newRotation, epoch, salt);
        Proposal storage p = proposals[id];
        if (p.approved[msg.sender]) revert AlreadyVoted();
        p.approved[msg.sender] = true;
        ++p.votes;
        emit Voted(id, msg.sender, nextCommitment, epoch);
        if (p.votes == threshold) {
            p.readyAt = block.timestamp + delay;
            emit Ready(id, p.readyAt);
        }
    }

    function execute(bytes32 nextCommitment, uint64 newRotation, uint256 epoch, bytes32 salt) external {
        ensureInstalled(epoch);
        bytes32 id = proposalId(nextCommitment, newRotation, epoch, salt);
        uint256 readyAt = proposals[id].readyAt;
        if (readyAt == 0 || block.timestamp < readyAt || block.timestamp >= readyAt + window) {
            revert OutsideRecoveryWindow();
        }
        // A successful recovery removes the module and increments the account's epoch.
        account.recover(nextCommitment, newRotation, epoch);
        emit Recovered(id, nextCommitment);
    }

    function ensureInstalled(uint256 epoch) private view {
        if (account.recoveryModule() != address(this) || account.recoveryEpoch() != epoch) revert InactivePolicy();
    }
}
