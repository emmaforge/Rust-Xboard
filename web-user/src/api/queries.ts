import { useQuery } from '@tanstack/react-query';
import { apiClient, unwrapEnvelope } from './client';

export function useCommConfig() {
  return useQuery({
    queryKey: ['user', 'comm', 'config'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/comm/config')),
    staleTime: 120_000,
  });
}

export function useSubscription() {
  return useQuery({
    queryKey: ['user', 'subscribe'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/getSubscribe')),
  });
}

export function useUserInfo(staleTime = 0) {
  return useQuery({
    queryKey: ['user', 'info'],
    queryFn: async () => unwrapEnvelope(await apiClient.GET('/api/v1/user/info')),
    staleTime,
  });
}
