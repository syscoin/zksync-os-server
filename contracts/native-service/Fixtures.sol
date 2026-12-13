// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {ExecutorFacet} from "era/state-transition/chain-deps/facets/Executor.sol";
import {IVerifier} from "era/state-transition/chain-interfaces/IVerifier.sol";
import {IZkSysNativeSettlementV1, IZkSysProverTimelockV1} from "contracts/src/zksys/ZkSysProofGateV1.sol";

import {ZkSysL2MessageV1} from "contracts/src/zksys/ZkSysServiceMessageReceiversV1.sol";
import {IL1BridgehubMinimal} from "contracts/src/zksys/ZkSysRegistryBridge.sol";
import {IZkSysPriorityCheckpointReceiverV1, PriorityCheckpointV1} from "contracts/src/zksys/ZkSysPriorityGuardV1.sol";

// Stand in for the diamond's already committed state and getter facets. Proof processing is inherited.
contract Settlement is ExecutorFacet, IZkSysNativeSettlementV1 {
    constructor(IVerifier verifier) reentrancyGuardInitializer {
        s.chainId = 5757;
        s.zksyncOS = true;
        s.verifier = verifier;
    }

    function allow(address timelock) external {
        s.validators[timelock] = true;
    }

    function commit(bytes calldata data) external {
        (StoredBatchInfo memory prev, StoredBatchInfo[] memory batches,) =
            abi.decode(data[1:], (StoredBatchInfo, StoredBatchInfo[], uint256[]));
        require(batches.length == 1 && batches[0].batchNumber == s.totalBatchesCommitted + 1);
        if (prev.batchNumber == 0) s.storedBatchHashes[0] = keccak256(abi.encode(prev));
        s.storedBatchHashes[batches[0].batchNumber] = keccak256(abi.encode(batches[0]));
        ++s.totalBatchesCommitted;
    }

    function getVerifier() external view returns (address) {
        return address(s.verifier);
    }

    function getChainId() external view returns (uint256) {
        return s.chainId;
    }

    function getSemverProtocolVersion() external pure returns (uint32, uint32, uint32) {
        return (0, 33, 2);
    }

    function getZKsyncOSMaxTxGasLimit() external view returns (uint64) {
        return _getZKsyncOSMaxTxGasLimit();
    }

    function getPubdataContent() external view returns (uint8) {
        return uint8(s.pubdataContent);
    }

    function getTotalBatchesVerified() external view returns (uint256) {
        return s.totalBatchesVerified;
    }

    function storedBatchHash(uint256 b) external view returns (bytes32) {
        return s.storedBatchHashes[b];
    }

    function isValidator(address v) external view returns (bool) {
        return s.validators[v];
    }

    function getTotalBatchesExecuted() external pure returns (uint256) {
        return 0;
    }

    function getFirstUnprocessedPriorityTx() external pure returns (uint256) {
        return 0;
    }

    function getTotalPriorityTxs() external pure returns (uint256) {
        return 0;
    }

    function getPriorityTreeStartIndex() external pure returns (uint256) {
        return 0;
    }

    function isPriorityQueueActive() external pure returns (bool) {
        return false;
    }
}

contract Timelock is IZkSysProverTimelockV1 {
    address public gate;

    function bind(address g) external {
        require(gate == address(0));
        gate = g;
    }

    function getRoleMemberCount(address, bytes32) external pure returns (uint256) {
        return 1;
    }

    function getRoleMember(address, bytes32, uint256) external view returns (address) {
        return gate;
    }

    function proveBatchesSharedBridge(address chain, uint256 from, uint256 to, bytes calldata data) external {
        require(msg.sender == gate);
        Settlement(chain).proveBatchesSharedBridge(chain, from, to, data);
    }
}

contract GatePriorityCheckpoint is IZkSysPriorityCheckpointReceiverV1 {
    bytes32 public immutable policyHash;
    uint256 public constant childChainId = 5757;

    constructor(bytes32 policy) {
        policyHash = policy;
    }

    function receiveCheckpoint(uint256, bytes32, PriorityCheckpointV1 calldata) external pure {
        revert();
    }

    function latestCheckpoint() external view returns (PriorityCheckpointV1 memory checkpoint) {
        checkpoint.rootBlockNumber = 1;
        checkpoint.rootTimestamp = uint64(block.timestamp);
        checkpoint.root = keccak256("");
    }
}

contract GateMessenger {
    bytes public lastMessage;

    function sendToL1(bytes calldata message) external returns (bytes32) {
        lastMessage = message;
        return keccak256(message);
    }
}

contract ServiceMessageVerifierMockV1 {
    bytes32 public expected;
    bool public enabled;

    function expectMessage(
        uint256 chain,
        uint256 blockNumber,
        uint256 index,
        uint16 txNumber,
        address sender,
        bytes calldata data
    ) external {
        expected = keccak256(abi.encode(chain, blockNumber, index, txNumber, sender, data));
        enabled = true;
    }

    function proveL2MessageInclusion(
        uint256 blockNumber,
        uint256 index,
        ZkSysL2MessageV1 calldata message,
        bytes32[] calldata
    ) external view returns (bool) {
        return enabled
            && expected
                == keccak256(
                abi.encode(uint256(0), blockNumber, index, message.txNumberInBatch, message.sender, message.data)
            );
    }
}

contract RootDrawHub is IL1BridgehubMinimal {
    bytes public payload;
    address public recipient;
    uint256 public chainId;

    function requestL2TransactionDirect(L2TransactionRequestDirect calldata request)
        external
        payable
        returns (bytes32)
    {
        payload = request.l2Calldata;
        recipient = request.l2Contract;
        chainId = request.chainId;
        return keccak256(payload);
    }
}
