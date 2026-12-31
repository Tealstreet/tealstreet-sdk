/** Display names only; callers still dispatch the original operation unchanged. */
export const algoActionLabel = (op: string): string => {
  switch (op) {
    case 'chaser:start':
      return 'Starting the chase';
    case 'chaser:terminate':
      return 'Stopping the chase';
    case 'twap:start':
      return 'Starting the TWAP';
    case 'twap:resume':
      return 'Resuming the TWAP';
    case 'twap:pause':
      return 'Pausing the TWAP';
    case 'twap:stop':
      return 'Stopping the TWAP';
    case 'grid:plan':
      return 'Planning the grid';
    case 'grid:start':
      return 'Starting the grid';
    case 'grid:update':
      return 'Changing the grid';
    case 'grid:pause':
      return 'Pausing the grid';
    case 'grid:resume':
      return 'Resuming the grid';
    case 'grid:stop':
      return 'Stopping the grid';
    case 'grid:state':
      return 'Restoring your grids';
    case 'exec':
      return 'Running this trading request';
    default:
      return 'This automated order request';
  }
};
